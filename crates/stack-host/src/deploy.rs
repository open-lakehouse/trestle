//! The deploy engine behind `trestle deploy`: it deploys a release to a branch of a hosting
//! platform, as a deploy repository's `deploy.toml` describes.
//!
//! It reads the release's [distribution manifest](olai_stack_topology::distribution) and the
//! repository's [deploy config](olai_stack_topology::deploy_config), both owned by
//! `olai-stack-topology`. Product work (migrations, grants) reaches it only as the manifest's
//! steps, so the engine never names a product.
