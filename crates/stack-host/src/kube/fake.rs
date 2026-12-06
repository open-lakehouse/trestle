//! [`FakeKubeCli`]: `kubectl` and `helm` as tests script them.

use std::fmt;
use std::sync::Mutex;

use async_trait::async_trait;

use super::engine::{KubeCli, KubeOutput, KubeTool};

/// A command the fake ran.
#[derive(Clone, PartialEq, Eq)]
pub struct FakeKubeCall {
    pub tool: KubeTool,
    pub args: Vec<String>,
    /// What it was given on stdin (a manifest, which may hold credentials).
    pub stdin: Option<String>,
}

impl FakeKubeCall {
    /// The arguments, space-separated.
    pub fn line(&self) -> String {
        format!("{} {}", self.tool.program(), self.args.join(" "))
    }
}

impl fmt::Debug for FakeKubeCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeKubeCall")
            .field("line", &self.line())
            .field("stdin", &self.stdin.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Records every call and answers each with the first scripted answer whose pattern its
/// command line contains, else an empty success.
#[derive(Default)]
pub struct FakeKubeCli {
    calls: Mutex<Vec<FakeKubeCall>>,
    answers: Mutex<Vec<(String, KubeOutput)>>,
}

impl FakeKubeCli {
    /// A fake that succeeds at everything, printing nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Answer commands whose line contains `pattern` with `stdout`, successfully.
    pub fn answer(&self, pattern: &str, stdout: &str) {
        self.answers.lock().unwrap().push((
            pattern.to_owned(),
            KubeOutput {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            },
        ));
    }

    /// Fail commands whose line contains `pattern`, printing `stderr`.
    pub fn fail(&self, pattern: &str, stderr: &str) {
        self.answers.lock().unwrap().push((
            pattern.to_owned(),
            KubeOutput {
                success: false,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            },
        ));
    }

    /// Every call so far, in order.
    pub fn calls(&self) -> Vec<FakeKubeCall> {
        self.calls.lock().unwrap().clone()
    }

    /// Every call's line, in order.
    pub fn lines(&self) -> Vec<String> {
        self.calls().iter().map(FakeKubeCall::line).collect()
    }
}

#[async_trait]
impl KubeCli for FakeKubeCli {
    async fn run(
        &self,
        tool: KubeTool,
        args: &[String],
        stdin: Option<String>,
    ) -> std::io::Result<KubeOutput> {
        let call = FakeKubeCall {
            tool,
            args: args.to_vec(),
            stdin,
        };
        let line = call.line();
        self.calls.lock().unwrap().push(call);
        Ok(self
            .answers
            .lock()
            .unwrap()
            .iter()
            .find(|(pattern, _)| line.contains(pattern))
            .map(|(_, out)| out.clone())
            .unwrap_or(KubeOutput {
                success: true,
                ..KubeOutput::default()
            }))
    }
}
