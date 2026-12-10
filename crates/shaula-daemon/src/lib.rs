//! Fleet/Profile application services, supervisors, reconcile loops and
//! bootstrap configuration for the Shaula daemon.

pub mod apply_intent;
pub mod bootstrap;
pub mod config;
pub mod daemon;
pub mod effect_gate;
pub mod forgejo_supervisor;
pub mod gitlab_supervisor;
pub mod handoff;
mod iac_metrics;
pub mod listener;
pub mod multi_target_supervisor;
mod pool_create;
mod pool_driver;
mod runner_operation;
pub mod service;
mod service_auth_format;
pub mod supervisor;
pub mod template_create_gate;

pub mod access_tokens;

mod diagnostic_capture;
pub mod workers;

pub mod worker_recovery;

pub mod auth_validation;

pub mod fleet_tasks;
