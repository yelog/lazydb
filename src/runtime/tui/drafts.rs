//! One job, one private editor channel. Never feed user data to the terminal.
use std::path::Path;
use tokio::sync::{mpsc, oneshot};

pub(super) struct Request {
    sql: String,
    source: Option<String>,
    reply: oneshot::Sender<bool>,
}

impl Request {
    pub(super) fn deliver(self, app: &mut crate::app::App) {
        if !self.reply.is_closed() {
            let _ = self
                .reply
                .send(app.accept_editor_draft(&self.sql, self.source.as_deref()));
        }
    }
}

pub(super) fn listen(bridge: Option<String>, root: &Path) -> mpsc::Receiver<Request> {
    let (tx, rx) = mpsc::channel(1);
    #[cfg(unix)]
    if let (Some(config), Some(root)) = (bridge, root.to_str().map(str::to_owned)) {
        tokio::spawn(async move {
            // An older or unavailable editor must never prevent TUI startup.
            let _ = unix::run(&config, &root, tx).await;
        });
    }
    #[cfg(not(unix))]
    drop((bridge, root, tx));
    rx
}

#[cfg(unix)]
mod unix {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{io, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
        time::timeout,
    };

    const MAX_SQL: usize = 1024 * 1024;
    const VERSION: &str = "draft-v1";
    const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Bridge {
        socket: String,
        token: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Draft {
        id: u64,
        project: String,
        sql: String,
        source: Option<String>,
    }

    async fn read(stream: &mut UnixStream, max: usize) -> io::Result<Vec<u8>> {
        let n = stream.read_u32().await? as usize;
        if n == 0 || n > max {
            return Err(INVALID.into());
        }
        let mut bytes = vec![0; n];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    async fn write(stream: &mut UnixStream, value: serde_json::Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(&value)?;
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    }

    pub(super) async fn run(config: &str, root: &str, tx: mpsc::Sender<Request>) -> io::Result<()> {
        let Bridge { socket, token } = serde_json::from_str(config)?;
        if token.len() != 64
            || !token.bytes().all(|c| c.is_ascii_hexdigit())
            || !Path::new(&socket).is_absolute()
        {
            return Err(INVALID.into());
        }
        let mut stream = timeout(Duration::from_secs(5), async {
            let mut stream = UnixStream::connect(socket).await?;
            write(
                &mut stream,
                json!({"version":VERSION, "proof": &token[..32]}),
            )
            .await?;
            let proof = read(&mut stream, 32).await?;
            if proof != token.as_bytes()[32..] {
                return Err(io::Error::from(INVALID));
            }
            write(
                &mut stream,
                json!({"version":VERSION, "project":root,"limit":MAX_SQL}),
            )
            .await?;
            Ok(stream)
        })
        .await??;
        let mut last = None;
        loop {
            let bytes = tokio::select! {
                _ = tx.closed() => return Ok(()),
                bytes = read(&mut stream, MAX_SQL*2+8192) => bytes?,
            };
            let draft: Draft = serde_json::from_slice(&bytes)?;
            let digest = Sha256::new()
                .chain_update(draft.sql.as_bytes())
                .chain_update([0])
                .chain_update(draft.source.as_deref().unwrap_or_default().as_bytes())
                .finalize();
            let id = draft.id;
            let status = if draft.project != root {
                "project"
            } else if id == 0
                || draft.sql.trim().is_empty()
                || draft.sql.len() > MAX_SQL
                || draft
                    .sql
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                "invalid"
            } else if let Some((old, hash, result)) = &last
                && id <= *old
            {
                if id == *old && *hash == digest {
                    *result
                } else {
                    "stale"
                }
            } else {
                let (reply, rx) = oneshot::channel();
                tx.send(Request {
                    sql: draft.sql,
                    source: draft.source,
                    reply,
                })
                .await
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
                let status = if matches!(timeout(Duration::from_secs(3), rx).await, Ok(Ok(true))) {
                    "opened"
                } else {
                    "busy"
                };
                last = Some((id, digest, status));
                status
            };
            write(&mut stream, json!({"id":id,"status":status})).await?;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn protocol_only_accepts_draft_fields() {
            for key in ["target", "execute", "path"] {
                let mut frame = json!({"id":1, "project":"/shop", "sql":"SELECT 1"});
                frame[key] = json!(true);
                assert!(serde_json::from_value::<Draft>(frame).is_err());
            }
        }

        #[tokio::test]
        async fn handshake_rejects_wrong_proof_before_disclosing_the_project() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sql");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            let config =
                json!({"socket":path,"token":"ab".repeat(16) + &"cd".repeat(16)}).to_string();
            let task = tokio::spawn(async move { run(&config, "/shop", tx).await });
            let (mut client, _) = listener.accept().await.unwrap();
            let hello: serde_json::Value =
                serde_json::from_slice(&read(&mut client, 512).await.unwrap()).unwrap();
            assert!(hello.get("project").is_none());
            client.write_u32(32).await.unwrap();
            client
                .write_all(hello["proof"].as_str().unwrap().as_bytes())
                .await
                .unwrap();
            assert_eq!(task.await.unwrap().unwrap_err().kind(), INVALID);
            assert!(rx.recv().await.is_none());
        }

        #[tokio::test]
        async fn private_channel_checks_identity_frames_and_replays_only_the_last_ack() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sql");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            let config = json!({"socket":path,"token":"ab".repeat(32)}).to_string();
            let task = tokio::spawn(async move { run(&config, "/shop", tx).await });
            let (mut client, _) = listener.accept().await.unwrap();
            let hello: serde_json::Value =
                serde_json::from_slice(&read(&mut client, 512).await.unwrap()).unwrap();
            assert_eq!(hello["proof"], "ab".repeat(16));
            client.write_u32(32).await.unwrap();
            client.write_all("ab".repeat(16).as_bytes()).await.unwrap();
            read(&mut client, 512).await.unwrap();
            let mut delivered = 0;
            for (id, root, sql, status) in [
                (1, "/other", "select 1", "project"),
                (1, "/shop", " ", "invalid"),
                (1, "/shop", "select '中文'", "opened"),
                (1, "/shop", "select '中文'", "opened"),
                (1, "/shop", "delete from t", "stale"),
                (2, "/shop", "select 2", "busy"),
            ] {
                write(&mut client, json!({"id":id,"project":root,"sql":sql}))
                    .await
                    .unwrap();
                let response = loop {
                    tokio::select! {
                        req = rx.recv() => {
                            delivered += 1;
                            let req = req.unwrap();
                            assert_eq!(req.sql, sql);
                            req.reply.send(id == 1).unwrap();
                        }
                        bytes = read(&mut client, 512) => break bytes.unwrap(),
                    }
                };
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&response).unwrap()["status"],
                    status
                );
            }
            assert_eq!(delivered, 2, "replayed ACK must not create a second draft");
            client.write_u32(u32::MAX).await.unwrap();
            assert_eq!(task.await.unwrap().unwrap_err().kind(), INVALID);
        }
    }
}
