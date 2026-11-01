//! Placeholder for the phone's link to its paired host (Plan 4, Tasks 2 and 3 fill it in).

use crate::terms::TermConn;
use dat_remote::client::TermStream;
use serde_json::Value;
use tokio::sync::broadcast;

const NOT_PAIRED: &str = "not paired";

pub struct PhoneCore;

impl PhoneCore {
    pub async fn call(&self, _name: &str, _args: Value) -> Result<Value, String> {
        Err(NOT_PAIRED.into())
    }
}

pub struct RemoteConn;

impl TermConn for RemoteConn {
    async fn call(&self, _name: &str, _args: Value) -> Result<Value, String> {
        Err(NOT_PAIRED.into())
    }

    async fn attach(&self, _id: &str, _cols: u16, _rows: u16) -> Result<TermStream, String> {
        Err(NOT_PAIRED.into())
    }

    async fn input(&self, _session: u32, _data: Vec<u8>) -> Result<(), String> {
        Err(NOT_PAIRED.into())
    }

    async fn resize(&self, _session: u32, _cols: u16, _rows: u16) -> Result<(), String> {
        Err(NOT_PAIRED.into())
    }

    async fn detach(&self, _session: u32) -> Result<(), String> {
        Err(NOT_PAIRED.into())
    }

    async fn events(&self) -> Result<broadcast::Receiver<(String, Value)>, String> {
        Err(NOT_PAIRED.into())
    }
}
