//! Batch persistence for received chunk resume state.
//!
//! Each chunk remains individually recorded before its ACK is returned. Concurrent
//! receive lanes share one SQLite transaction to reduce per-chunk commit overhead.

use super::TransferService;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(crate) struct PendingChunkState {
    pub task_id: String,
    pub index: usize,
    pub file: usize,
    pub offset: u64,
    pub bytes: u64,
    pub reply: oneshot::Sender<Result<bool, String>>,
}

pub(crate) struct ChunkStateRecord {
    pub task_id: String,
    pub index: usize,
    pub file: usize,
    pub offset: u64,
    pub bytes: u64,
}

pub(crate) fn spawn(service: Arc<TransferService>, mut rx: mpsc::Receiver<PendingChunkState>) {
    tokio::spawn(async move {
        loop {
            let first = tokio::select! {
                _ = service.shutdown.cancelled() => break,
                item = rx.recv() => item,
            };
            let Some(first) = first else { break };
            let mut batch = vec![first];
            let deadline = tokio::time::Instant::now() + crate::tuning::RECEIVE_STATE_BATCH_DELAY;
            while batch.len() < crate::tuning::RECEIVE_STATE_BATCH_SIZE {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Some(item)) => batch.push(item),
                    Ok(None) | Err(_) => break,
                }
            }

            let records = batch
                .iter()
                .map(|item| ChunkStateRecord {
                    task_id: item.task_id.clone(),
                    index: item.index,
                    file: item.file,
                    offset: item.offset,
                    bytes: item.bytes,
                })
                .collect::<Vec<_>>();
            match service.persist_received_chunks_batch(&records) {
                Ok(inserted) => {
                    for (item, inserted) in batch.into_iter().zip(inserted) {
                        let _ = item.reply.send(Ok(inserted));
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    for item in batch {
                        let _ = item.reply.send(Err(message.clone()));
                    }
                }
            }
        }
    });
}
