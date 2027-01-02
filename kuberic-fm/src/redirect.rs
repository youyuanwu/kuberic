//! Volatile evidence omitted from LFUM. The grant fixes the original slots,
//! incarnations, failed pair and both election epochs.
use anyhow::{ensure, Context, Result};
use fube_ra::{entity as ra, protocol::*};
use serde::{Deserialize, Serialize};

use crate::{Config, Placement, Recovery};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sample {
    range: (i64, i64),
    history: (i64, i64, i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Vote {
    Recommendation(Sample),
    Query(Sample),
    CompletedPrimary((i64, i64)),
    CompletedSecondary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Redirect {
    Dispatch((i64, i64)),
    Replay((i64, i64)),
}

impl Redirect {
    // Channels follow the original slots, not arrival order. The first
    // survivor was nominated first; the second was selected.
    fn agree(votes: &[Option<Vote>], pending: bool) -> Result<Self> {
        match votes {
            [Some(Vote::Recommendation(a)), Some(Vote::Query(b))]
                if pending && a == b && a.range.0 >= 0 && a.range.1 >= 0 && a.history.2 >= 0 =>
            {
                Ok(Self::Dispatch(a.range))
            }
            [Some(Vote::CompletedSecondary), Some(Vote::CompletedPrimary(range))]
                if range.0 >= 0 && range.1 >= 0 =>
            {
                Ok(Self::Replay(*range))
            }
            _ => anyhow::bail!("missing or conflicting redirect histories"),
        }
    }
}

impl Recovery {
    pub fn redirected(&self) -> bool {
        self.primary_removed()
            && self.removed.as_ref().is_some_and(|removed| {
                removed
                    .termination
                    .configuration_epoch
                    .checked_add(2 * 0x1_0000_0001)
                    == Some(self.expected.configuration_epoch)
            })
    }

    pub fn redirect_baseline(&self, epoch: i64) -> Option<&crate::CompletedConfiguration> {
        let before = self.pending_removal.as_ref()?.completed.as_ref()?;
        (self.redirected() && before.configuration_epoch.checked_add(0x1_0000_0001) == Some(epoch))
            .then_some(before)
    }

    pub(crate) fn redirect(&self, votes: &[Option<Vote>]) -> Result<Option<Redirect>> {
        if !self.redirected() {
            ensure!(
                votes.iter().all(Option::is_none),
                "unexpected redirect evidence"
            );
            return Ok(None);
        }
        Redirect::agree(votes, self.pending_removal.is_some()).map(Some)
    }

    pub(crate) fn redirect_vote(
        &self,
        config: &Config,
        local: &Placement,
        snapshot: &ra::Snapshot,
    ) -> Result<Vote> {
        let state = snapshot
            .committed
            .as_deref()
            .filter(|_| !snapshot.fenced)
            .context("missing redirect state")?;
        let selected = local.identity.id == self.expected.primary_node_id;
        let roster = state
            .configuration
            .as_ref()
            .context("missing redirect roster")?;
        if state.body.unit.current.configuration == self.expected.configuration_epoch {
            if !selected {
                return Ok(Vote::CompletedSecondary);
            }
            let swap = state
                .swap
                .as_ref()
                .context("missing redirected promotion")?;
            let mut stable = roster.replicas.0.clone();
            for replica in &mut stable {
                (replica.first_lsn, replica.last_lsn) = (-1, -1);
            }
            self.replay_redirect(config, &stable, &swap.intent)?;
            return Ok(Vote::CompletedPrimary(selected_range(&swap.intent)?));
        }

        let unit = self.attempt_unit(config)?;
        let prior = state
            .reconfiguration
            .as_ref()
            .context("missing prior admission")?;
        ensure!(
            self.redirect_baseline(unit.current.configuration).is_some()
                && state.body.unit == unit
                && roster.unit == unit
                && roster.service == config.service.native()
                && prior.stage == ra::ConfigurationStage::Complete
                && prior.error == 0
                && !prior.secondary_loss
                && prior.request.unit.current == unit.previous
                && prior.request.service == roster.service
                && !state.fm_primary
                && state.body.replica.service_endpoint.is_empty()
                && state.body.replica.node
                    == local.identity.native().map_err(anyhow::Error::msg)?
                && roster.replicas.0.contains(&state.body.replica),
            "redirect does not follow the original admission"
        );
        let original = config.primary_index()?;
        let mut survivors = config
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != original)
            .map(|(_, p)| p);
        let first = survivors.next().context("missing first candidate")?;
        let source = first.identity.native().map_err(anyhow::Error::msg)?;
        let winner = survivors
            .next()
            .context("missing second candidate")?
            .identity
            .native()
            .map_err(anyhow::Error::msg)?;
        let target = roster
            .replicas
            .0
            .iter()
            .find(|r| r.node == winner)
            .context("missing selected survivor")?;
        let reply = if selected {
            let query = state
                .progress_query
                .as_ref()
                .context("missing first election query")?;
            ensure!(
                state.swap.is_none()
                    && state.remote_idles.is_empty()
                    && query.source == source
                    && query.error == 0
                    && query.request
                        == AddInstance {
                            unit: unit.clone(),
                            service: roster.service.clone(),
                            replica: Replica {
                                node: target.node.clone(),
                                id: target.id,
                                instance: target.instance,
                                ..Default::default()
                            },
                        },
                "changed first election query"
            );
            query
                .reply
                .as_ref()
                .context("unanswered first election query")?
        } else {
            let peer = state
                .redirect_survivor()
                .context("missing drained recommendation")?;
            let swap = state.swap.as_ref().unwrap();
            let mut intent = roster.clone();
            for r in &mut intent.replicas.0 {
                if r.node == source {
                    r.current_role = NativeReplicaRole::Primary;
                } else if r.previous_role == NativeReplicaRole::Primary {
                    r.current_role = NativeReplicaRole::None;
                }
            }
            ensure!(
                swap.intent == intent && peer.node == target.node,
                "changed first election intent"
            );
            &swap.remote_progress[0]
        };
        let sample = &reply.replica.replica;
        let mut expected = target.clone();
        let range = (sample.first_lsn, sample.last_lsn);
        (expected.first_lsn, expected.last_lsn) = range;
        ensure!(
            reply.replica.unit == unit && reply.replica.error == 0 && *sample == expected,
            "changed first election reply"
        );
        let history = &reply.deactivation;
        let sample = Sample {
            range,
            history: (
                history.epoch.data_loss,
                history.epoch.configuration,
                history.catchup_lsn,
            ),
        };
        Ok(if selected {
            Vote::Query(sample)
        } else {
            Vote::Recommendation(sample)
        })
    }

    /// The completed candidate, not its progress-free LFUM, owns the E2 input.
    pub fn replay_redirect(
        &self,
        config: &Config,
        members: &[Replica],
        retained: &Configuration,
    ) -> Result<DoReconfiguration> {
        ensure!(self.redirected(), "not a redirected promotion");
        let mut request = self.reconstruct(config, members)?.request;
        apply_range(&mut request, selected_range(retained)?)?;
        ensure!(
            request.configuration == *retained,
            "changed redirected request"
        );
        Ok(request)
    }

    pub(crate) fn attempt_unit(&self, config: &Config) -> Result<FailoverUnit> {
        let mut unit = self.unit(config)?;
        unit.current.configuration -= 0x1_0000_0001;
        unit.previous = unit.current;
        unit.previous.configuration -= 0x1_0000_0001;
        Ok(unit)
    }
}

fn selected_range(intent: &Configuration) -> Result<(i64, i64)> {
    let primary = intent
        .replicas
        .0
        .iter()
        .find(|r| r.current_role == NativeReplicaRole::Primary)
        .context("missing selected candidate")?;
    ensure!(
        primary.first_lsn >= 0 && primary.last_lsn >= 0,
        "missing selected progress"
    );
    Ok((primary.first_lsn, primary.last_lsn))
}

pub(crate) fn apply_range(request: &mut DoReconfiguration, range: (i64, i64)) -> Result<()> {
    let primary = request
        .configuration
        .replicas
        .0
        .iter_mut()
        .find(|r| r.current_role == NativeReplicaRole::Primary)
        .context("missing redirected Primary")?;
    (primary.first_lsn, primary.last_lsn) = range;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_needs_distinct_matching_histories_and_a_pending_loss() {
        let sample = Sample {
            range: (1, 9),
            history: (1, 0x1_0000_0002, 0),
        };
        let first = Some(Vote::Recommendation(sample));
        let selected = Some(Vote::Query(sample));
        let votes = [first, selected];
        assert_eq!(
            Redirect::agree(&votes, true).unwrap(),
            Redirect::Dispatch((1, 9))
        );
        assert!(Redirect::agree(&votes, false).is_err());
        for other in [
            None,
            first,
            Some(Vote::Query(Sample {
                range: (1, 8),
                ..sample
            })),
            Some(Vote::Query(Sample {
                history: (1, 0x1_0000_0002, 1),
                ..sample
            })),
            Some(Vote::CompletedPrimary(sample.range)),
        ] {
            assert!(Redirect::agree(&[first, other], true).is_err());
        }
        assert!(Redirect::agree(&[Some(Vote::CompletedSecondary), selected], true).is_err());
    }
}
