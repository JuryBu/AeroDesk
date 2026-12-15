#![cfg(windows)]

mod native;
mod worker;

pub use worker::{run_worker, Inspection, Worker, WorkerInterrupt};
