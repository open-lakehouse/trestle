//! The generated `codegen/py_stream.rs` of the Python bindings: what the methods of
//! server-streaming RPCs return, when the root client is built on the Connect clients.

use quote::quote;

use crate::codegen::format_tokens_static;

/// The `py_stream.rs` file. `PyStream<T>` is `collections.abc.Iterator[T]` in the stubs, and
/// `PyAsyncStream<T>`, of the `_async` methods (`async_methods`), `AsyncIterator[T]`.
pub(crate) fn generate(module: &str, async_methods: bool) -> String {
    let async_iterator = async_methods.then(|| {
        quote! {
            fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
                slf
            }

            /// An `asyncio.Future` of the next message. Needs a running event loop.
            fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                let messages = self.messages.clone();
                crate::codegen::runtime::init_async_runtime();
                ::pyo3_async_runtimes::tokio::future_into_py(py, async move {
                    next(messages)
                        .await?
                        .ok_or_else(|| ::pyo3::exceptions::PyStopAsyncIteration::new_err(()))
                })
            }
        }
    });
    let async_stream = async_methods.then(|| {
        quote! {
            /// A [`MessageStream`] of `T` that Python reads with `async for`.
            pub struct PyAsyncStream<T>(pub PyStream<T>);

            impl<'py, T: IntoPyObject<'py>> IntoPyObject<'py> for PyAsyncStream<T> {
                type Target = MessageStream;
                type Output = Bound<'py, MessageStream>;
                type Error = PyErr;
                const OUTPUT_TYPE: ::pyo3::inspect::PyStaticExpr = ::pyo3::type_hint_subscript!(
                    ::pyo3::type_hint_identifier!("collections.abc", "AsyncIterator"),
                    T::OUTPUT_TYPE
                );

                fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
                    Bound::new(py, self.0.stream)
                }
            }
        }
    });

    let tokens = quote! {
        //! What the methods of server-streaming requests return.

        use std::marker::PhantomData;
        use std::sync::Arc;

        use futures::stream::{BoxStream, Stream, StreamExt};
        use pyo3::prelude::*;
        use pyo3::IntoPyObjectExt;

        /// The messages still to come; `None` once the stream ended, failed or was closed.
        type Messages = Arc<::tokio::sync::Mutex<Option<BoxStream<'static, PyResult<Py<PyAny>>>>>>;

        /// The next message, or `None` at the end. An error ends the stream.
        async fn next(messages: Messages) -> PyResult<Option<Py<PyAny>>> {
            let mut messages = messages.lock().await;
            let Some(stream) = messages.as_mut() else {
                return Ok(None);
            };
            let message = stream.next().await.transpose();
            if !matches!(message, Ok(Some(_))) {
                *messages = None;
            }
            message
        }

        /// The messages of a server-streaming request, read as they arrive: an iterator, which
        /// blocks for each message, and an async iterator. The request is sent when the first
        /// message is read.
        #[pyclass(name = "MessageStream", module = #module)]
        pub struct MessageStream {
            messages: Messages,
        }

        #[pymethods]
        impl MessageStream {
            fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
                slf
            }

            fn __next__(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
                crate::codegen::runtime::block_on(py, next(self.messages.clone()))?
            }

            #async_iterator

            /// Stop reading, which ends the request.
            fn close(&self, py: Python<'_>) -> PyResult<()> {
                let messages = self.messages.clone();
                crate::codegen::runtime::block_on(py, async move {
                    *messages.lock().await = None;
                })
            }
        }

        /// A [`MessageStream`] of `T` that Python reads with `for`.
        pub struct PyStream<T> {
            stream: MessageStream,
            message: PhantomData<T>,
        }

        impl<T> PyStream<T>
        where
            T: for<'a> IntoPyObject<'a> + Send + 'static,
        {
            pub fn new(messages: impl Stream<Item = PyResult<T>> + Send + 'static) -> Self {
                let messages = messages
                    .map(|message| {
                        message.and_then(|message| {
                            Python::attach(|py| message.into_py_any(py))
                        })
                    })
                    .boxed();
                Self {
                    stream: MessageStream {
                        messages: Arc::new(::tokio::sync::Mutex::new(Some(messages))),
                    },
                    message: PhantomData,
                }
            }
        }

        impl<'py, T: IntoPyObject<'py>> IntoPyObject<'py> for PyStream<T> {
            type Target = MessageStream;
            type Output = Bound<'py, MessageStream>;
            type Error = PyErr;
            const OUTPUT_TYPE: ::pyo3::inspect::PyStaticExpr = ::pyo3::type_hint_subscript!(
                ::pyo3::type_hint_identifier!("collections.abc", "Iterator"),
                T::OUTPUT_TYPE
            );

            fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
                Bound::new(py, self.stream)
            }
        }

        #async_stream
    };
    format_tokens_static(tokens)
}
