//! Test doubles for the worker code: an executor that needs no Docker or Claude, and a raw
//! protocol client.

use crate::config::{Agent, Workspace};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, ShippedFile, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::Outcome;
use crate::worker::proto::{self, Msg};
use anyhow::bail;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

mod executor;
mod gateway;
mod host;
mod paired;
mod protocol;

pub(crate) use executor::*;
pub(crate) use gateway::*;
pub(crate) use host::*;
pub(crate) use paired::*;
pub(crate) use protocol::*;
