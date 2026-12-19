use super::{
    peers::PeerStore,
    protocol::{self, Response},
    transport::Channel,
};
use crate::{
    error::{AppError, AppResult},
    transfer::{TaskRuntime, TransferService},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct SessionGuard(Arc<TaskRuntime>);
impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.0.state_sessions.fetch_sub(1, Ordering::SeqCst);
        self.0.state_updates.send_replace(());
    }
}

pub(crate) struct StateSession {
    handle: Option<tokio::task::JoinHandle<()>>,
    transfers: Arc<TransferService>,
    id: String,
}
impl StateSession {
    pub(crate) fn detach(mut self) {
        self.handle.take();
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .map_or(true, tokio::task::JoinHandle::is_finished)
    }
}
impl Drop for StateSession {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let keep_for_source_resolution = self
                .transfers
                .record(&self.id)
                .is_ok_and(|task| task.status == "paused" && task.source_issue.is_some());
            if !keep_for_source_resolution {
                handle.abort();
            }
        }
    }
}

pub(crate) fn spawn(
    mut channel: Channel,
    transfers: Arc<TransferService>,
    peers: Arc<PeerStore>,
    id: String,
    revision: u64,
) -> StateSession {
    let runtime = transfers.runtime(&id);
    runtime.state_sessions.fetch_add(1, Ordering::SeqCst);
    let guard = SessionGuard(runtime);
    let session_transfers = transfers.clone();
    let session_id = id.clone();
    let handle = tokio::spawn(async move {
        let _guard = guard;
        if let Err(error) = exchange(
            &mut channel,
            session_transfers.clone(),
            peers,
            &session_id,
            revision,
        )
        .await
        {
            disconnected(&session_transfers, &session_id, &error);
        }
    });
    StateSession {
        handle: Some(handle),
        transfers,
        id,
    }
}

pub(crate) async fn serve(
    channel: &mut Channel,
    transfers: Arc<TransferService>,
    peers: Arc<PeerStore>,
    id: &str,
    revision: u64,
) -> AppResult<()> {
    let runtime = transfers.runtime(id);
    runtime.state_sessions.fetch_add(1, Ordering::SeqCst);
    let _guard = SessionGuard(runtime);
    let result = exchange(channel, transfers.clone(), peers, id, revision).await;
    if let Err(error) = &result {
        disconnected(&transfers, id, error);
    }
    result
}

fn disconnected(transfers: &TransferService, id: &str, error: &AppError) {
    if transfers.shutdown.is_cancelled()
        || transfers.runtime(id).state_sessions.load(Ordering::SeqCst) > 1
    {
        return;
    }
    let mut interrupted = false;
    let _ = transfers.edit(id, |task| {
        if task.source_issue.is_none() && should_mark_interrupted(&task.status) {
            task.recovery_epoch = task.recovery_epoch.saturating_add(1);
            task.status = "interrupted".into();
            task.error = None;
            task.event("Connection interrupted");
            interrupted = true;
        }
    });
    if interrupted {
        tracing::warn!(task = %id, %error, "Task state connection was interrupted");
    }
}

fn should_mark_interrupted(status: &str) -> bool {
    [
        "connecting",
        "queued",
        "waiting",
        "accepted",
        "transferring",
    ]
    .contains(&status)
}

async fn exchange(
    channel: &mut Channel,
    transfers: Arc<TransferService>,
    peers: Arc<PeerStore>,
    id: &str,
    mut revision: u64,
) -> AppResult<()> {
    let runtime = transfers.runtime(id);
    let mut events = runtime.control_events.subscribe();
    let task = transfers.record(id)?;
    let peer = task.peer_id.clone();
    let wire_id = task.wire_id.clone();
    let finish_sent = Arc::new(AtomicBool::new(false));
    let finish_received = Arc::new(AtomicBool::new(false));
    let receive_finish_sent = finish_sent.clone();
    let receive_finish_received = finish_received.clone();
    let receive = async {
        loop {
            let response: Response =
                protocol::read_frame_with_timeout(&mut *channel.reader, protocol::IO_TIMEOUT)
                    .await?;
            match response {
                Response::StateHeartbeat => {}
                Response::TaskEvent { revision, status } => {
                    let is_finish = status == "finish";
                    transfers
                        .apply_remote_state(&peer, &wire_id, revision, &status)
                        .await?;
                    if is_finish {
                        receive_finish_received.store(true, Ordering::SeqCst);
                        if receive_finish_sent.load(Ordering::SeqCst) {
                            return Ok::<(), AppError>(());
                        }
                    }
                    if matches!(status.as_str(), "resumed" | "accepted")
                        && transfers.record(id)?.direction == "send"
                        && !transfers.is_active(id)
                    {
                        transfers.start_task(peers.clone(), id.to_string());
                        return Ok::<(), AppError>(());
                    }
                }
                _ => return Err(AppError::BadRequest("Unsupported task action".into())),
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), AppError>(())
    };
    let send_finish_sent = finish_sent.clone();
    let send_finish_received = finish_received.clone();
    let send = async {
        if task.state_revision > revision {
            if let Some(status) = TransferService::control_status(&task) {
                protocol::write_frame(
                    &mut *channel.writer,
                    &Response::TaskEvent {
                        revision: task.state_revision,
                        status: status.into(),
                    },
                )
                .await?;
                revision = task.state_revision;
                runtime
                    .state_sent_revision
                    .store(revision, Ordering::SeqCst);
                runtime.state_updates.send_replace(());
                if status == "finish" {
                    send_finish_sent.store(true, Ordering::SeqCst);
                    if send_finish_received.load(Ordering::SeqCst) {
                        return Ok::<(), AppError>(());
                    }
                }
            }
        }
        let mut heartbeat = tokio::time::interval(crate::tuning::QUIC_KEEPALIVE);
        loop {
            tokio::select! {
                _ = heartbeat.tick() => protocol::write_frame(
                    &mut *channel.writer, &Response::StateHeartbeat,
                ).await?,
                changed = events.changed() => {
                    changed.map_err(|_| AppError::Other("Task state event stream closed".into()))?;
                    let event = events.borrow_and_update().clone();
                    if let Some((next, status)) = event {
                        if next > revision {
                            let is_finish = status == "finish";
                            protocol::write_frame(&mut *channel.writer, &Response::TaskEvent {
                                revision: next, status,
                            }).await?;
                            revision = next;
                            runtime.state_sent_revision.store(revision,Ordering::SeqCst);
                            runtime.state_updates.send_replace(());
                            if is_finish {
                                send_finish_sent.store(true, Ordering::SeqCst);
                                if send_finish_received.load(Ordering::SeqCst) {
                                    return Ok::<(), AppError>(());
                                }
                            }
                        }
                    }
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), AppError>(())
    };
    tokio::select! {
        _ = transfers.shutdown.cancelled() => Ok(()),
        result = receive => result,
        result = send => result,
    }
}
