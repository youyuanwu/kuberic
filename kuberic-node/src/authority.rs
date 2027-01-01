//! Kuberic-owned authority policy for native admission.

use fube_ra::entity as ra;
pub use fube_ra::{entity::FmSession, protocol::NodeInstance};
use std::sync::Mutex;

pub(crate) struct Authority {
    state: Mutex<State>,
}

struct State {
    source: NodeInstance,
    pending: Option<FmSession>,
}

impl Authority {
    pub(crate) fn new(source: NodeInstance) -> Self {
        Self {
            state: Mutex::new(State {
                source,
                pending: None,
            }),
        }
    }

    pub(crate) fn authorize(
        &self,
        expected: &FmSession,
        successor: FmSession,
        generations: &ra::GenerationState,
    ) -> ra::Result<()> {
        let mut state = self.state.lock().expect("authority state");
        if expected.source != state.source || expected.generation != generations.receive {
            return Err(ra::Failure::Admission(
                "FM successor requires the exact predecessor",
            ));
        }
        if let Some(authorized) = &state.pending {
            return if authorized == &successor {
                Ok(())
            } else {
                Err(ra::Failure::Admission(
                    "a different FM successor is already authorized",
                ))
            };
        }
        if expected.source.id == [0; 16]
            || expected.source.instance == 0
            || expected.generation.owner != expected.source.id
            || successor.source.id != expected.source.id
            || successor.source.instance <= expected.source.instance
            || successor.generation.owner != expected.source.id
            || successor.generation.generation <= 0
            || !generations.proposed.older_than(&successor.generation)
            || !generations.receive.older_than(&successor.generation)
        {
            return Err(ra::Failure::Admission(
                "FM successor must advance the configured incarnation and generation",
            ));
        }
        state.pending = Some(successor);
        Ok(())
    }
}

impl ra::FmAuthority for Authority {
    fn source(&self) -> NodeInstance {
        self.state.lock().expect("authority state").source.clone()
    }

    fn admit(
        &self,
        source: &NodeInstance,
        header: &fube_ra::protocol::GenerationHeader,
        message: ra::FmMessage,
        generations: &ra::GenerationState,
    ) -> ra::Result<()> {
        let state = self.state.lock().expect("authority state");
        let allowed = match message {
            ra::FmMessage::GenerationProposal | ra::FmMessage::GenerationUpdate => {
                state.pending.as_ref().map_or_else(
                    || source == &state.source && header.number == generations.receive,
                    |pending| source == &pending.source && header.number == pending.generation,
                )
            }
            ra::FmMessage::Control => {
                source == &state.source && header.number == generations.receive
            }
            ra::FmMessage::LfumUploadReply => source == &state.source,
        };
        if allowed && !header.for_fm_replica {
            Ok(())
        } else {
            Err(ra::Failure::Admission(
                "FM traffic requires the exact locally authorized source and round",
            ))
        }
    }

    fn generation_updated(
        &self,
        source: &NodeInstance,
        header: &fube_ra::protocol::GenerationHeader,
    ) {
        let mut state = self.state.lock().expect("authority state");
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| &pending.source == source && pending.generation == header.number)
        {
            state.source = state
                .pending
                .take()
                .expect("matching pending authority")
                .source;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fube_node::control::ControlledNode;
    use std::time::Duration;
    use tokio::time::Instant;
    struct Snapshot {
        node: NodeInstance,
        fm: FmSession,
    }
    use fube_hosting::local::{Activation, Options};
    use fube_node::{
        control::{
            controlled::{Admission, BindingId, ControlEvent},
            ingress::{Ingress, Placement, Profile},
            wire::{self, Link, NodeClient, NodeRequest},
        },
        local::Node,
    };
    use fube_ra::entity as ra;
    use fube_ra::protocol::{GenerationHeader, GenerationUpdate, NodeDescription};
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

    async fn links(local: &NodeInstance, session: &FmSession) -> (Link, Link) {
        crate::tests::links(
            local,
            &session.source,
            GenerationHeader {
                number: session.generation.clone(),
                for_fm_replica: false,
            },
            false,
        )
        .await
    }

    async fn local_node(
        initial: &Snapshot,
    ) -> (ControlledNode, BindingId, Link, Arc<Authority>, Arc<Store>) {
        let authority = Arc::new(Authority::new(initial.fm.source.clone()));
        let store = Arc::new(
            Store::new(Box::new(MemoryBackend::new()), Settings::default())
                .await
                .unwrap(),
        );
        let node = Node::new_with_fm_authority(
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
            authority.clone(),
        )
        .unwrap();
        let (link, fm) = links(&initial.node, &initial.fm).await;
        let ingress = Ingress::new(
            Profile::Stateless,
            true,
            Default::default(),
            initial.fm.source.clone(),
            Placement {
                node: initial.node.clone(),
                replica: 1,
                incarnation: 1,
            },
            vec![],
        )
        .unwrap();
        let (node, binding) =
            ControlledNode::new(node, ingress, NodeDescription::default(), &link).unwrap();
        (node, binding, fm, authority, store)
    }

    async fn event(node: &mut ControlledNode) -> ControlEvent {
        tokio::time::timeout_at(wire::deadline(), node.next_event())
            .await
            .unwrap()
            .unwrap()
    }

    async fn revoke(node: &mut ControlledNode, binding: BindingId, fm: &Link) {
        node.revoke_fm(binding, wire::deadline()).unwrap();
        assert_eq!(event(node).await, ControlEvent::Closed(binding));
        fm.close().await.unwrap();
    }

    #[tokio::test]
    async fn successor_link_negotiates_before_ordinary_control_changes_owner() {
        let initial = snapshot();
        let (mut node, old, original, authority, store) = local_node(&initial).await;
        let mut next = initial.fm.clone();
        next.source.instance += 1;
        next.generation.generation += 1;
        revoke(&mut node, old, &original).await;
        assert!(node.prepare_fm_rebind(old, next.clone()).is_err());
        node.with_generation_state(|state| authority.authorize(&initial.fm, next.clone(), state))
            .unwrap();
        let header = GenerationHeader {
            number: next.generation.clone(),
            for_fm_replica: false,
        };
        let cancelled = node.prepare_fm_rebind(old, next.clone()).unwrap();
        let (link, fm) = links(&initial.node, &next).await;
        node.cancel_fm_rebind(old).unwrap();
        assert!(node.rebind_fm(cancelled, link.clone()).is_err());
        let mut other = next.clone();
        other.source.instance += 1;
        assert!(node
            .with_generation_state(|state| { authority.authorize(&initial.fm, other, state) })
            .is_err());
        let permit = node.prepare_fm_rebind(old, next.clone()).unwrap();
        let id = node.rebind_fm(permit, link.clone()).unwrap();
        let (reply, update) = tokio::join!(fm.generation_proposal(&header), async {
            let frame = link.receive(wire::deadline()).await.unwrap().unwrap();
            assert!(matches!(
                node.admit_fm(id, frame).unwrap(),
                Admission::Accepted
            ));
            let update =
                NodeRequest::generation_update(&GenerationUpdate::default(), &header).unwrap();
            NodeClient::new(&fm).unwrap().send(update).await.unwrap();
            let frame = link.receive(wire::deadline()).await.unwrap().unwrap();
            let Admission::Retained(frame) = node.admit_fm(id, frame).unwrap() else {
                panic!("update overtook the candidate proposal");
            };
            assert_eq!(event(&mut node).await, ControlEvent::ProposalApplied);
            assert_eq!(event(&mut node).await, ControlEvent::GenerationReply);
            frame
        });
        assert_eq!(reply.unwrap().current, next.generation);
        assert_eq!(node.fm_session(), initial.fm);
        assert!(matches!(
            node.admit_fm(id, *update).unwrap(),
            Admission::Accepted
        ));
        assert_eq!(node.fm_session(), next);
        assert_eq!(node.generation_state().send, initial.fm.generation);
        assert!(node.activate_fm(id).is_err());
        node.advance(Instant::now()).unwrap();
        let (uploaded, ()) = tokio::join!(event(&mut node), async {
            let upload = fm.receive(wire::deadline()).await.unwrap().unwrap();
            upload
                .reply
                .unwrap()
                .lfum_upload(&fm, |body| {
                    assert_eq!(body.generation, next.generation);
                    Ok(header.clone())
                })
                .await
                .unwrap();
        });
        assert!(matches!(uploaded, ControlEvent::Upload(_)));
        assert_eq!(node.generation_state().send, next.generation);
        node.activate_fm(id).unwrap();
        revoke(&mut node, id, &fm).await;
        assert!(node.terminate().unwrap());
        assert!(node
            .try_close_executor(Duration::from_secs(3))
            .await
            .unwrap());
        assert!(store.close().await.unwrap().is_clean());
    }

    #[tokio::test]
    async fn extension_owns_exact_grants_and_retires_original_uploads_after_handover() {
        use fube_ra::protocol::{GenerationHeader, GenerationUpdate};
        let initial = snapshot();
        let authority = Arc::new(Authority::new(initial.fm.source.clone()));
        let store = Store::new(Box::new(MemoryBackend::new()), Settings::default())
            .await
            .unwrap();
        let executor = ra::Executor::new_with_fm_authority(
            Arc::new(store.clone()),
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
            authority.clone(),
        )
        .unwrap();
        let header = |session: &FmSession| GenerationHeader {
            number: session.generation.clone(),
            for_fm_replica: false,
        };
        let mut successor = initial.fm.clone();
        successor.source.instance += 1;
        successor.generation.generation += 1;
        assert!(executor
            .process_generation_proposal(&successor.source, &header(&successor))
            .is_err());
        for (instance, generation) in [(0, 2), (1, 2), (2, 1), (2, 0)] {
            let mut invalid = successor.clone();
            invalid.source.instance = instance;
            invalid.generation.generation = generation;
            assert!(executor
                .with_generation_state(|generations| {
                    authority.authorize(&initial.fm, invalid, generations)
                })
                .is_err());
        }
        for source in [false, true] {
            let mut invalid = successor.clone();
            if source {
                invalid.source.id = [9; 16];
            } else {
                invalid.generation.owner = [9; 16];
            }
            assert!(executor
                .with_generation_state(|generations| {
                    authority.authorize(&initial.fm, invalid, generations)
                })
                .is_err());
        }
        executor
            .process_generation_update(
                &initial.fm.source,
                &GenerationUpdate::default(),
                &header(&initial.fm),
            )
            .unwrap();
        let old_upload = executor.take_lfum_inventory().unwrap().unwrap();
        for _ in 0..2 {
            executor
                .with_generation_state(|generations| {
                    authority.authorize(&initial.fm, successor.clone(), generations)
                })
                .unwrap();
        }
        assert_eq!(executor.fm_session(), initial.fm);
        assert!(executor
            .process_generation_proposal(&initial.fm.source, &header(&successor))
            .is_err());
        let mut wrong_round = successor.clone();
        wrong_round.generation.generation += 1;
        assert!(executor
            .process_generation_proposal(&successor.source, &header(&wrong_round))
            .is_err());
        let control = |session: &FmSession| ra::Command::ServiceTypeReply {
            body: Box::default(),
            source: session.source.clone(),
            generation: header(session),
        };
        for session in [
            successor.clone(),
            FmSession {
                source: initial.fm.source.clone(),
                generation: successor.generation.clone(),
            },
        ] {
            assert!(matches!(
                executor
                    .submit(control(&session))
                    .unwrap()
                    .wait(Duration::from_secs(3))
                    .await,
                Err(ra::Failure::Admission(_))
            ));
        }
        executor
            .process_generation_proposal(&successor.source, &header(&successor))
            .unwrap();
        executor
            .process_generation_update(
                &successor.source,
                &GenerationUpdate::default(),
                &header(&successor),
            )
            .unwrap();
        assert_eq!(executor.fm_session(), successor);
        assert_eq!(executor.generation_state().send, initial.fm.generation);
        assert_eq!(executor.pending_lfum_uploads(), 2);
        assert!(!executor
            .complete_lfum_upload(old_upload.upload, &initial.fm.source, &header(&initial.fm))
            .unwrap());
        assert_eq!(executor.pending_lfum_uploads(), 1);
        assert!(matches!(
            executor
                .submit(control(&FmSession {
                    source: initial.fm.source.clone(),
                    generation: successor.generation.clone(),
                }))
                .unwrap()
                .wait(Duration::from_secs(3))
                .await,
            Err(ra::Failure::Admission(_))
        ));
        assert!(executor
            .process_generation_proposal(&initial.fm.source, &header(&wrong_round))
            .is_err());
        let new_upload = executor.take_lfum_inventory().unwrap().unwrap();
        assert!(executor
            .complete_lfum_upload(new_upload.upload, &successor.source, &header(&successor))
            .unwrap());
        assert_eq!(executor.pending_lfum_uploads(), 0);
        assert_eq!(executor.generation_state().send, successor.generation);
        assert_eq!(
            executor
                .submit(control(&successor))
                .unwrap()
                .wait(Duration::from_secs(3))
                .await
                .unwrap(),
            ra::Disposition::Applied
        );
        executor.close(Duration::from_secs(3)).await.unwrap();
        assert!(store.close().await.unwrap().is_clean());
    }
}
