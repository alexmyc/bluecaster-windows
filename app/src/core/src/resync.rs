//! `bluecaster-core.exe --resync`: asks the running core of this user to
//! restart the A2DP stream (stream.resync over its pipe): headphones that
//! grew their playout buffer on their own start it from scratch, with about
//! 50 ms of silence instead of a reconnection. Meant for a shortcut key.
//!
//! Exit code 0 when the stream restarts, 2 when no core runs, 1 otherwise
//! (no A2DP stream streams, no answer).

use std::time::Duration;

use ipc::{ClientMessage, Method, PROTOCOL_VERSION};
use serde_json::Value;

/// Connecting and the answer
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Sends stream.resync over the first of `names` that exists; Ok(None) when
/// it was taken, Ok(Some(code)) with the error code it was refused with
async fn request_resync(names: &[String]) -> std::io::Result<Option<String>> {
    let pipe = crate::quit::open_first(names).await?;
    let (mut rd, mut wr) = tokio::io::split(pipe);
    let io = |e: ipc::FrameError| std::io::Error::other(e.to_string());
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        client: format!("bluecaster-resync/{}", env!("CARGO_PKG_VERSION")),
    };
    ipc::write_frame(&mut wr, &hello).await.map_err(io)?;
    ipc::write_frame(&mut wr, &ClientMessage::Request { id: 1, call: Method::StreamResync }).await.map_err(io)?;
    loop {
        let msg: Option<Value> = ipc::read_frame(&mut rd).await.map_err(io)?;
        let Some(msg) = msg else { return Err(std::io::Error::other("the core closed the pipe")) };
        match msg.get("type").and_then(Value::as_str) {
            Some("reject") => {
                let reason = msg.get("reason").and_then(Value::as_str).unwrap_or("");
                return Err(std::io::Error::other(format!("rejected: {reason}")));
            }
            Some("response") if msg.get("id").and_then(Value::as_u64) == Some(1) => {
                return Ok(msg.pointer("/error/code").and_then(Value::as_str).map(str::to_owned));
            }
            _ => {}
        }
    }
}

pub fn run() -> i32 {
    if !win_sys::single_instance::is_held(&ipc::core_mutex_name()) {
        eprintln!("bluecaster-core --resync: BlueCaster is not running");
        return 2;
    }
    let sid = match win_sys::pipe::current_user_sid() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("bluecaster-core --resync: user SID: {e}");
            return 1;
        }
    };
    let names = [ipc::pipe_name(&sid)];
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("bluecaster-core --resync: {e}");
            return 1;
        }
    };
    match rt.block_on(async { tokio::time::timeout(REQUEST_TIMEOUT, request_resync(&names)).await }) {
        Ok(Ok(None)) => 0,
        Ok(Ok(Some(code))) => {
            eprintln!("bluecaster-core --resync: {code}");
            1
        }
        Ok(Err(e)) => {
            eprintln!("bluecaster-core --resync: {e}");
            1
        }
        Err(_) => {
            eprintln!("bluecaster-core --resync: no answer");
            1
        }
    }
}
