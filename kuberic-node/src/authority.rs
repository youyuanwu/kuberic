//! Kuberic-owned delivery and test boundary for the live native owner hook.

use std::{future::Future, time::Duration};

use fube_node::local::Node;
pub use fube_ra::{entity::FmSession, protocol::NodeInstance};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub node: NodeInstance,
    pub fm: FmSession,
}

pub trait LocalAuthority: Send + Sync {
    fn snapshot(&self) -> impl Future<Output = Result<Snapshot>> + Send;
    fn authorize(
        &self,
        expected: FmSession,
        successor: FmSession,
    ) -> impl Future<Output = Result<()>> + Send;
}

pub struct Client {
    requests: mpsc::Sender<Request>,
    timeout: Duration,
}

pub struct Requests {
    requests: mpsc::Receiver<Request>,
}

enum Operation {
    Snapshot(oneshot::Sender<Result<Snapshot>>),
    Authorize {
        expected: FmSession,
        successor: FmSession,
        reply: oneshot::Sender<Result<()>>,
    },
}

struct Request {
    deadline: Instant,
    operation: Operation,
}

/// One queued request; both queueing and response share the supplied budget.
pub fn channel(timeout: Duration) -> Result<(Client, Requests)> {
    if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
        return Err("local authority requires a finite positive request budget".into());
    }
    let (sender, receiver) = mpsc::channel(1);
    Ok((
        Client {
            requests: sender,
            timeout,
        },
        Requests { requests: receiver },
    ))
}

impl Client {
    async fn request<T>(
        &self,
        operation: impl FnOnce(oneshot::Sender<Result<T>>) -> Operation,
    ) -> Result<T> {
        let deadline = Instant::now() + self.timeout;
        let (reply, response) = oneshot::channel();
        tokio::time::timeout_at(deadline, async {
            self.requests
                .send(Request {
                    deadline,
                    operation: operation(reply),
                })
                .await
                .map_err(|_| "local authority owner is closed".to_owned())?;
            response
                .await
                .map_err(|_| "local authority owner stopped before replying".to_owned())?
        })
        .await
        .map_err(|_| {
            "local authority request timed out; an authorization may have applied; retry only the exact request"
                .to_owned()
        })?
    }
}

impl LocalAuthority for Client {
    async fn snapshot(&self) -> Result<Snapshot> {
        self.request(Operation::Snapshot).await
    }

    async fn authorize(&self, expected: FmSession, successor: FmSession) -> Result<()> {
        self.request(|reply| Operation::Authorize {
            expected,
            successor,
            reply,
        })
        .await
    }
}

impl Request {
    fn serve(
        self,
        snapshot: impl FnOnce() -> Snapshot,
        authorize: impl FnOnce(FmSession, FmSession) -> Result<()>,
    ) {
        if Instant::now() >= self.deadline {
            return;
        }
        match self.operation {
            Operation::Snapshot(reply) => {
                let _ = reply.send(Ok(snapshot()));
            }
            Operation::Authorize {
                expected,
                successor,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = authorize(expected, successor);
                    // Dropping the caller cannot undo an already applied grant.
                    let _ = reply.send(result);
                }
            }
        }
    }
}

impl Requests {
    pub(crate) fn advance(&mut self, node: &Node, identity: &NodeInstance) {
        if let Ok(request) = self.requests.try_recv() {
            request.serve(
                || Snapshot {
                    node: identity.clone(),
                    fm: node.fm_session(),
                },
                |expected, successor| {
                    node.authorize_fm_successor(&expected, successor)
                        .map_err(crate::err)
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fube_hosting::local::{Activation, Options};
    use fube_ra::entity as ra;
    use fube_ra_store::{MemoryBackend, Settings, Store};
    use std::sync::Arc;

    fn snapshot() -> Snapshot {
        let mut fm = FmSession {
            source: NodeInstance {
                id: [2; 16],
                instance: 1,
            },
            generation: Default::default(),
        };
        fm.generation.owner = fm.source.id;
        fm.generation.generation = 1;
        Snapshot {
            node: NodeInstance {
                id: [1; 16],
                instance: 1,
            },
            fm,
        }
    }

    #[tokio::test]
    async fn local_channel_preserves_exact_requests_and_native_errors_and_closes_with_owner() {
        let (client, mut requests) = channel(Duration::from_secs(3)).unwrap();
        let expected = snapshot();
        let (observed, ()) = tokio::join!(client.snapshot(), async {
            requests.requests.recv().await.unwrap().serve(
                || expected.clone(),
                |_, _| panic!("snapshot must not authorize"),
            );
        });
        assert_eq!(observed.unwrap(), expected);
        let mut successor = expected.fm.clone();
        successor.source.instance += 1;
        successor.generation.generation += 1;
        let (result, ()) = tokio::join!(
            client.authorize(expected.fm.clone(), successor.clone()),
            async {
                requests.requests.recv().await.unwrap().serve(
                    || panic!("authorization must not read another snapshot"),
                    |actual_expected, actual_successor| {
                        assert_eq!(actual_expected, expected.fm);
                        assert_eq!(actual_successor, successor);
                        Err("native admission refused".into())
                    },
                );
            },
        );
        assert_eq!(result.unwrap_err(), "native admission refused");
        drop(requests);
        assert!(client.snapshot().await.unwrap_err().contains("closed"));
    }

    #[tokio::test]
    async fn timed_out_and_cancelled_queued_authorizations_never_apply_later() {
        for cancel in [false, true] {
            let (client, mut requests) = channel(Duration::from_millis(10)).unwrap();
            let expected = snapshot().fm;
            let mut successor = expected.clone();
            successor.source.instance += 1;
            successor.generation.generation += 1;
            let queued = if cancel {
                let mut request = Box::pin(client.authorize(expected, successor));
                let queued = tokio::select! {
                    result = &mut request => panic!("request completed without owner: {result:?}"),
                    queued = requests.requests.recv() => queued.unwrap(),
                };
                drop(request);
                queued
            } else {
                assert!(client
                    .authorize(expected, successor)
                    .await
                    .unwrap_err()
                    .contains("timed out"));
                requests.requests.recv().await.unwrap()
            };
            queued.serve(
                || panic!("cancelled authorization must not read a snapshot"),
                |_, _| panic!("cancelled or expired queued authorization must not apply"),
            );
        }
    }

    #[tokio::test]
    async fn host_delivery_preserves_live_native_identity_and_exact_pending_grant_checks() {
        let initial = snapshot();
        let store = Arc::new(
            Store::new(Box::new(MemoryBackend::new()), Settings::default())
                .await
                .unwrap(),
        );
        let mut node = Node::new(
            Activation::new(Options::new(std::env::temp_dir())).unwrap(),
            store.clone(),
            ra::Admission {
                local_node: initial.node.clone(),
                fm_source: initial.fm.source.clone(),
                generation: initial.fm.generation.clone(),
                owner_ready: true,
                node_open: true,
                node_activated: true,
                fabric_upgrading: false,
            },
            ra::Settings::default(),
        )
        .unwrap();
        async fn drive(requests: &mut Requests, node: &Node, identity: &NodeInstance) {
            tokio::time::timeout(Duration::from_secs(3), async {
                while requests.requests.is_empty() {
                    tokio::task::yield_now().await;
                }
                requests.advance(node, identity);
            })
            .await
            .unwrap();
        }
        let (client, mut requests) = channel(Duration::from_secs(3)).unwrap();
        let (observed, ()) = tokio::join!(
            client.snapshot(),
            drive(&mut requests, &node, &initial.node),
        );
        assert_eq!(observed.unwrap(), initial);
        let mut successor = initial.fm.clone();
        successor.source.instance += 1;
        successor.generation.generation += 1;
        for _ in 0..2 {
            let (result, ()) = tokio::join!(
                client.authorize(initial.fm.clone(), successor.clone()),
                drive(&mut requests, &node, &initial.node),
            );
            result.unwrap();
        }
        assert_eq!(node.fm_session(), initial.fm);
        let mut wrong = initial.fm.clone();
        wrong.source.instance += 1;
        let (result, ()) = tokio::join!(
            client.authorize(wrong, successor.clone()),
            drive(&mut requests, &node, &initial.node),
        );
        assert!(result.unwrap_err().contains("exact predecessor"));
        successor.source.instance += 1;
        successor.generation.generation += 1;
        let (result, ()) = tokio::join!(
            client.authorize(initial.fm.clone(), successor),
            drive(&mut requests, &node, &initial.node),
        );
        assert!(result.unwrap_err().contains("already authorized"));
        assert!(node.terminate().unwrap());
        node.close_executor(Duration::from_secs(3)).await.unwrap();
        assert!(store.close().await.unwrap().is_clean());
    }
}
