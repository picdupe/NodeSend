use super::*;
use crate::{
    config::AppPaths,
    network::{
        protocol::{Request, Response},
        transport, NetworkManager, NetworkOptions,
    },
    service::AppService,
    transfer::{
        model::{incoming_id, random_id, Manifest},
        source,
    },
};
use std::{path::PathBuf, sync::Arc, time::Duration};

struct Fixture {
    root: PathBuf,
    service: Arc<TransferService>,
    id: String,
}
impl Fixture {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("rc-{}", &random_id()[..8]));
        let app = AppService::init(AppPaths::new(root.join("data"))).unwrap();
        let service = TransferService::new(app).unwrap();
        std::fs::write(root.join("a"), vec![7; 33]).unwrap();
        std::fs::write(root.join("b"), vec![8; 19]).unwrap();
        let files = vec![
            root.join("a").to_string_lossy().into(),
            root.join("b").to_string_lossy().into(),
        ];
        let (manifest, _) = source::collect(files.clone(), false).unwrap();
        let id = service
            .create_outgoing(
                "peer".into(),
                "peer".into(),
                "test".into(),
                files,
                false,
                false,
                None,
            )
            .await
            .unwrap();
        service
            .edit(&id, |t| {
                t.attach_manifest(Manifest::new(manifest.entries, 8, false));
                t.scan_complete = true;
                t.digest = t.manifest.digest();
            })
            .unwrap();
        Self { root, service, id }
    }
    fn receive(&self) {
        let inbox = self.root.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let inbox = inbox.canonicalize().unwrap();
        self.service
            .edit(&self.id, |t| {
                t.direction = "receive".into();
                t.status = "paused".into();
                t.destination = Some(inbox.to_string_lossy().into());
                t.targets = t
                    .manifest
                    .entries
                    .iter()
                    .map(|e| Some(inbox.join(&e.path).to_string_lossy().into()))
                    .collect();
            })
            .unwrap();
        self.service.save_decision(&self.id).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.shutdown.cancel();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn source_version_replacement_preserves_other_files_when_chunk_indices_shift() {
    let f = Fixture::new().await;
    let task = f.service.record(&f.id).unwrap();
    for (i, c) in task.manifest.chunks().iter().enumerate() {
        f.service
            .mark_chunk_done(&f.id, i, c.length as u64)
            .unwrap();
    }
    let mut replacement = task.manifest.entries[0].clone();
    replacement.size = 81;
    f.service.replace_file_entry(&f.id, 0, replacement).unwrap();
    let updated = f.service.record(&f.id).unwrap();
    let base = updated.manifest.file_base(1);
    assert_eq!(updated.completed, (base..base + 3).collect());
    assert_eq!(updated.completed_bytes, 19);
    assert_eq!(updated.wire_id, task.wire_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_protocol_repairs_deleted_publication_and_ack_is_idempotent() {
    let f = Fixture::new().await;
    let receiver_root = f.root.join("receiver");
    let app = AppService::init(AppPaths::new(receiver_root.join("data"))).unwrap();
    let net = NetworkManager::start_with(
        app,
        NetworkOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            discovery: false,
        },
    )
    .await
    .unwrap();
    let sender_app = AppService::init(AppPaths::new(f.root.join("sender-data"))).unwrap();
    let sender = NetworkManager::start_with(
        sender_app.clone(),
        NetworkOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            discovery: false,
        },
    )
    .await
    .unwrap();
    let peer = sender
        .add_endpoint(format!("127.0.0.1:{}", net.tcp_port), None, false)
        .await
        .unwrap();
    let endpoint = sender.peers.get(&peer.node_id).unwrap().endpoints[0].clone();
    let original = f.service.record(&f.id).unwrap();
    let wire = original.wire_id.clone();
    let incoming = incoming_id(&sender_app.identity.node_id, &wire);
    let inbox = receiver_root.join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let inbox = inbox.canonicalize().unwrap();
    let mut task = original.clone();
    task.id = incoming.clone();
    task.peer_id = sender_app.identity.node_id.clone();
    task.direction = "receive".into();
    task.status = "accepted".into();
    task.destination = Some(inbox.to_string_lossy().into());
    task.targets = task
        .manifest
        .entries
        .iter()
        .map(|e| Some(inbox.join(&e.path).to_string_lossy().into()))
        .collect();
    net.transfers.insert(task).unwrap();
    net.transfers.save_decision(&incoming).unwrap();
    let mut channel = transport::connect(&sender_app, &endpoint, Some(&peer.node_id), true, false)
        .await
        .unwrap();
    transport::hello(&mut channel, &sender_app).await.unwrap();
    assert!(matches!(
        channel
            .request(&Request::Poll { id: wire.clone() })
            .await
            .unwrap(),
        Response::State { .. }
    ));
    for (index, c) in original.manifest.chunks().iter().enumerate() {
        let bytes = f.service.read_chunk(&original, *c).await.unwrap();
        assert!(matches!(
            channel
                .chunk(
                    &Request::Chunk {
                        id: wire.clone(),
                        index,
                        file: c.file,
                        offset: c.offset,
                        length: bytes.len(),
                        sha256: None,
                    },
                    &bytes
                )
                .await
                .unwrap(),
            Response::Ack
        ));
    }
    for (file, entry) in original.manifest.entries.iter().enumerate() {
        if !entry.directory {
            channel
                .notify(&Request::FileEnd {
                    id: wire.clone(),
                    file,
                })
                .await
                .unwrap();
        }
    }
    let _ = channel
        .request(&Request::Poll { id: wire.clone() })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !net.transfers.is_completed(&incoming, 1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    net.transfers.await_writes(&incoming).await.unwrap();
    assert!(
        matches!(channel.request(&Request::RecoveryProbe{id:wire.clone(),epoch:0}).await.unwrap(),Response::RecoveryFiles{files,..} if files.is_empty())
    );
    net.transfers
        .edit(&incoming, |t| {
            t.recovery_epoch = 1;
        })
        .unwrap();
    std::fs::write(inbox.join("a"), vec![0; 33]).unwrap();
    let Response::RecoveryFiles { epoch, files } = channel
        .request(&Request::RecoveryProbe {
            id: wire.clone(),
            epoch: 0,
        })
        .await
        .unwrap()
    else {
        panic!("missing recovery response");
    };
    assert_eq!(epoch, 1);
    assert_eq!(files.len(), 2);
    assert_ne!(
        files.iter().find(|(i, _)| *i == 0).unwrap().1.as_deref(),
        Some(hash_file(&f.root.join("a")).unwrap().as_str())
    );
    assert!(matches!(
        channel
            .request(&Request::RecoveryAck {
                id: wire.clone(),
                epoch,
                repair: vec![0]
            })
            .await
            .unwrap(),
        Response::Ack
    ));
    assert!(
        matches!(channel.request(&Request::RecoveryProbe{id:wire.clone(),epoch:0}).await.unwrap(),Response::RecoveryFiles{files,..} if files.is_empty())
    );
    for (index, c) in original
        .manifest
        .chunks()
        .iter()
        .enumerate()
        .filter(|(_, c)| c.file == 0)
    {
        let bytes = f.service.read_chunk(&original, *c).await.unwrap();
        assert!(matches!(
            channel
                .chunk(
                    &Request::Chunk {
                        id: wire.clone(),
                        index,
                        file: c.file,
                        offset: c.offset,
                        length: bytes.len(),
                        sha256: None,
                    },
                    &bytes
                )
                .await
                .unwrap(),
            Response::Ack
        ));
    }
    channel
        .notify(&Request::FileEnd {
            id: wire.clone(),
            file: 0,
        })
        .await
        .unwrap();
    let _ = channel
        .request(&Request::Poll { id: wire.clone() })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !net.transfers.is_completed(&incoming, 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    net.transfers.await_writes(&incoming).await.unwrap();
    std::fs::remove_file(inbox.join("a")).unwrap();
    let response = channel
        .request(&Request::Commit { id: wire.clone() })
        .await
        .unwrap();
    assert!(matches!(response,Response::Repair{ref files} if files==&vec![0]));
    assert!(!net.transfers.is_completed(&incoming, 0));
    let first_chunk = original.manifest.chunk(0).unwrap();
    let stale = vec![0; first_chunk.length];
    assert!(channel
        .chunk(
            &Request::Chunk {
                id: wire.clone(),
                index: 0,
                file: 0,
                offset: crate::transfer::CHUNK_SIZE,
                length: stale.len(),
                sha256: None,
            },
            &stale
        )
        .await
        .is_err());
    assert!(!net.transfers.is_completed(&incoming, 0));
    for (index, c) in original
        .manifest
        .chunks()
        .iter()
        .enumerate()
        .filter(|(_, c)| c.file == 0)
    {
        let bytes = f.service.read_chunk(&original, *c).await.unwrap();
        assert!(matches!(
            channel
                .chunk(
                    &Request::Chunk {
                        id: wire.clone(),
                        index,
                        file: c.file,
                        offset: c.offset,
                        length: bytes.len(),
                        sha256: None,
                    },
                    &bytes
                )
                .await
                .unwrap(),
            Response::Ack
        ));
    }
    channel
        .notify(&Request::FileEnd {
            id: wire.clone(),
            file: 0,
        })
        .await
        .unwrap();
    let _ = channel
        .request(&Request::Poll { id: wire.clone() })
        .await
        .unwrap();
    assert!(matches!(
        channel
            .request(&Request::Commit { id: wire.clone() })
            .await
            .unwrap(),
        Response::Ack
    ));
    assert!(matches!(
        channel
            .request(&Request::Commit { id: wire.clone() })
            .await
            .unwrap(),
        Response::Ack
    ));
    assert_eq!(std::fs::read(inbox.join("a")).unwrap(), vec![7; 33]);
    assert_eq!(std::fs::read(inbox.join("b")).unwrap(), vec![8; 19]);
    net.shutdown().await;
    sender.shutdown().await;
}

async fn actual_sender_source_issue(missing: bool, finish_at_sender: bool) {
    let root = std::env::temp_dir().join(format!("v-{}", &random_id()[..8]));
    let sender_app = AppService::init(AppPaths::new(root.join("s"))).unwrap();
    let receiver_app = AppService::init(AppPaths::new(root.join("r"))).unwrap();
    let options = || NetworkOptions {
        bind: "127.0.0.1:0".parse().unwrap(),
        discovery: false,
    };
    let sender = NetworkManager::start_with(sender_app.clone(), options())
        .await
        .unwrap();
    let receiver = NetworkManager::start_with(receiver_app.clone(), options())
        .await
        .unwrap();
    let peer = sender
        .add_endpoint(format!("127.0.0.1:{}", receiver.tcp_port), None, false)
        .await
        .unwrap();
    let first = root.join("first.bin");
    let second = root.join("second.bin");
    std::fs::write(&first, vec![3; 33]).unwrap();
    std::fs::write(&second, vec![9; 19]).unwrap();
    let id = sender
        .transfers
        .create_outgoing(
            peer.node_id,
            peer.display_name,
            "test".into(),
            vec![
                first.to_string_lossy().into(),
                second.to_string_lossy().into(),
            ],
            false,
            false,
            None,
        )
        .await
        .unwrap();
    sender
        .transfers
        .edit(&id, |t| {
            t.scan_complete = true;
            t.digest = t.manifest.digest();
        })
        .unwrap();
    let original = sender.transfers.record(&id).unwrap();
    let wire = original.wire_id.clone();
    let incoming = incoming_id(&sender_app.identity.node_id, &wire);
    let inbox = root.join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let inbox = inbox.canonicalize().unwrap();
    let mut received = original.clone();
    received.id = incoming.clone();
    received.direction = "receive".into();
    received.peer_id = sender_app.identity.node_id.clone();
    received.status = "accepted".into();
    received.destination = Some(inbox.to_string_lossy().into());
    received.targets = received
        .manifest
        .entries
        .iter()
        .map(|e| Some(inbox.join(&e.path).to_string_lossy().into()))
        .collect();
    receiver.transfers.insert(received).unwrap();
    receiver.transfers.save_decision(&incoming).unwrap();
    if missing {
        std::fs::remove_file(&first).unwrap();
    } else {
        std::fs::write(&first, vec![5; 81]).unwrap();
    }
    sender
        .transfers
        .start_task(sender.peers.clone(), id.clone());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let task = sender.transfers.record(&id).unwrap();
            if task.status == "paused"
                && task
                    .source_issue
                    .as_ref()
                    .is_some_and(|i| i.kind == if missing { "missing" } else { "changed" })
                && sender
                    .transfers
                    .runtime(&id)
                    .state_sessions
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > 0
                && receiver
                    .transfers
                    .record(&incoming)
                    .unwrap()
                    .source_issue
                    .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!inbox.join("first.bin").exists());
    if missing {
        let finish_node = if finish_at_sender { &sender } else { &receiver };
        let finish_id = if finish_at_sender {
            id.clone()
        } else {
            incoming.clone()
        };
        finish_node
            .action(finish_id, "finish".into())
            .await
            .unwrap();
    } else {
        sender.action(id.clone(), "resume".into()).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let task = sender.transfers.record(&id).unwrap();
            if task.status
                == if missing {
                    "partial_completed"
                } else {
                    "completed"
                }
                && receiver.transfers.record(&incoming).unwrap().status
                    == if missing {
                        "partial_completed"
                    } else {
                        "completed"
                    }
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let sender_task = sender.transfers.record(&id).unwrap();
        let receiver_task = receiver.transfers.record(&incoming).unwrap();
        panic!(
            "Timed out waiting for partial completion: sender_status={} sender_error={:?} sender_remote_revision={} receiver_status={} receiver_revision={} sender_state_sessions={} sender_state_sent_revision={} receiver_state_sessions={} receiver_state_sent_revision={}",
            sender_task.status,
            sender_task.error,
            sender_task.remote_state_revision,
            receiver_task.status,
            receiver_task.state_revision,
            sender.transfers.runtime(&id).state_sessions.load(std::sync::atomic::Ordering::SeqCst),
            sender.transfers.runtime(&id).state_sent_revision.load(std::sync::atomic::Ordering::SeqCst),
            receiver.transfers.runtime(&incoming).state_sessions.load(std::sync::atomic::Ordering::SeqCst),
            receiver.transfers.runtime(&incoming).state_sent_revision.load(std::sync::atomic::Ordering::SeqCst),
        )
    });
    assert_eq!(sender.transfers.record(&id).unwrap().wire_id, wire);
    if missing {
        assert_eq!(
            receiver.transfers.record(&incoming).unwrap().status,
            "partial_completed"
        );
        assert!(receiver
            .transfers
            .record(&incoming)
            .unwrap()
            .abandoned_files
            .contains(&0));
        assert!(!inbox.join("first.bin").exists());
    } else {
        assert_eq!(std::fs::read(inbox.join("first.bin")).unwrap(), vec![5; 81]);
        assert_eq!(
            std::fs::read(inbox.join("second.bin")).unwrap(),
            vec![9; 19]
        );
    }
    sender.shutdown().await;
    receiver.shutdown().await;
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[tokio::test]
async fn active_source_handle_denies_write_but_allows_reads() {
    let f = Fixture::new().await;
    let task = f.service.record(&f.id).unwrap();
    let handle = f
        .service
        .send_handle(&f.id, 0, &task.sources, &task.manifest.entries[0])
        .await
        .unwrap();
    assert!(std::fs::File::open(f.root.join("a")).is_ok());
    assert!(std::fs::OpenOptions::new()
        .write(true)
        .open(f.root.join("a"))
        .is_err());
    assert!(std::fs::remove_file(f.root.join("a")).is_err());
    f.service.release_send_files(&f.id);
    drop(handle);
    assert!(std::fs::OpenOptions::new()
        .write(true)
        .open(f.root.join("a"))
        .is_ok());
}

#[tokio::test]
async fn recovery_probe_returns_the_received_file_manifest_without_disk_checks() {
    let f = Fixture::new().await;
    f.receive();
    let mut entries = f.service.record(&f.id).unwrap().manifest.entries;
    for index in 2..5 {
        let mut entry = entries[0].clone();
        entry.path = format!("file{index}");
        entries.push(entry);
    }
    let inbox = f.root.join("inbox").canonicalize().unwrap();
    f.service
        .edit(&f.id, |t| {
            t.attach_manifest(Manifest::new(entries, 8, false));
            t.targets = t
                .manifest
                .entries
                .iter()
                .map(|e| Some(inbox.join(&e.path).to_string_lossy().into()))
                .collect();
            t.recovery_epoch = 1;
        })
        .unwrap();
    let task = f.service.record(&f.id).unwrap();
    for file in [4, 0, 3, 1, 2] {
        let target = task.targets[file]
            .clone()
            .expect("manifest entry has a receive target");
        f.service
            .journal_transition(
                &f.id,
                file,
                task.manifest.entries[file].size,
                "received",
                Some(&target),
            )
            .unwrap();
    }
    let Response::RecoveryFiles { files, epoch } = f.service.recovery_probe(&f.id).await.unwrap()
    else {
        panic!("probe response missing");
    };
    assert_eq!(epoch, 1);
    assert_eq!(
        files.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![2, 1, 3, 0, 4]
    );
    assert!(files.iter().all(|(_, hash)| hash.is_some()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_sender_pauses_on_source_change_and_resume_replaces_only_that_version() {
    actual_sender_source_issue(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receiver_can_finish_missing_source_over_the_existing_duplex_session() {
    actual_sender_source_issue(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sender_can_finish_missing_source_over_the_existing_duplex_session() {
    actual_sender_source_issue(true, true).await;
}
