//! Configured-link bindings and the byte-facing State compatibility boundary.
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use fube_node::control::wire::{
    self, BootstrapMethod, DeferredReply, FmPayload, FmReport, Incoming, Link, NodeClient,
    NodeRequest, ReplyOutcome,
};
use fube_ra::protocol::*;
use furpc::Message;

use crate::Outbound;

#[derive(Debug, PartialEq)]
pub(crate) enum Report {
    NodeUp(NodeUp),
    ReplicaUp(ReplicaUp),
    ServiceTypeNotification(ServiceTypeNotification),
    ServiceTypeStatus(bool, ServiceTypeUpdate),
    ReplicaEndpointUpdated(AddInstance),
    ChangeConfiguration(Configuration),
    AddPrimaryReply(AddPrimaryReply),
    AddReplicaReply(AddReplicaReply),
    RemoveReplicaReply(RemoveReplicaReply),
    DeleteReplicaReply(DeleteReplicaReply),
    DoReconfigurationReply(ConfigurationReply),
}

fn fm_body<T>(payload: FmPayload<T>) -> Result<T> {
    let (body, owner) = payload.into_parts().map_err(anyhow::Error::msg)?;
    ensure!(owner == Owner::Fm, "foreign native report owner");
    Ok(body)
}

impl Report {
    fn from_link(incoming: &Incoming, link: &Link) -> Result<Self> {
        Ok(
            match incoming.fm_report(link).map_err(anyhow::Error::msg)? {
                FmReport::ReplicaUp(p) => Self::ReplicaUp(fm_body(p)?),
                FmReport::ServiceTypeNotification(p) => Self::ServiceTypeNotification(fm_body(p)?),
                FmReport::ServiceTypeStatus { enabled, payload } => {
                    Self::ServiceTypeStatus(enabled, fm_body(payload)?)
                }
                FmReport::ReplicaEndpointUpdated(p) => Self::ReplicaEndpointUpdated(fm_body(p)?),
                FmReport::ChangeConfiguration(p) => Self::ChangeConfiguration(fm_body(p)?),
                FmReport::LifecycleReply {
                    primary: true,
                    removing: false,
                    payload,
                } => Self::AddPrimaryReply(fm_body(payload)?),
                FmReport::LifecycleReply {
                    primary: true,
                    removing: true,
                    payload,
                } => Self::DeleteReplicaReply(fm_body(payload)?),
                FmReport::AddReplicaReply(p) => Self::AddReplicaReply(fm_body(p)?),
                FmReport::RemoveReplicaReply(p) => Self::RemoveReplicaReply(fm_body(p)?),
                FmReport::DoReconfigurationReply(p) => Self::DoReconfigurationReply(fm_body(p)?),
                _ => bail!("unsupported external-FM report"),
            },
        )
    }

    // Standalone State callers have no original Link or cached FmReport.
    fn decode(message: &Message) -> Result<Self> {
        wire::predecode(message).map_err(anyhow::Error::msg)?;
        Ok(
            match wire::action(message).map_err(anyhow::Error::msg)?.as_str() {
                "NodeUp" => Self::NodeUp(decode_node_up(message)?),
                "ReplicaUp" => Self::ReplicaUp(decode_replica_up(message)?.0),
                "ServiceTypeNotification" => {
                    Self::ServiceTypeNotification(decode_service_type_notification(message)?)
                }
                "ServiceTypeEnabled" => {
                    Self::ServiceTypeStatus(true, decode_service_type_enabled(message)?)
                }
                "ServiceTypeDisabled" => {
                    Self::ServiceTypeStatus(false, decode_service_type_disabled(message)?)
                }
                "ReplicaEndpointUpdated" => {
                    Self::ReplicaEndpointUpdated(decode_replica_endpoint_updated(message)?.0)
                }
                "ChangeConfiguration" => {
                    Self::ChangeConfiguration(decode_change_configuration(message)?.0)
                }
                "AddPrimaryReply" => Self::AddPrimaryReply(decode_add_primary_reply(message)?.0),
                "AddReplicaReply" => Self::AddReplicaReply(decode_add_replica_reply(message)?.0),
                "RemoveReplicaReply" => {
                    let (reply, owner) = decode_remove_replica_reply(message)?;
                    ensure!(owner == Owner::Fm, "foreign removal owner");
                    Self::RemoveReplicaReply(reply)
                }
                "DeleteReplicaReply" => {
                    Self::DeleteReplicaReply(decode_delete_replica_reply(message)?.0)
                }
                "DoReconfigurationReply" => {
                    Self::DoReconfigurationReply(decode_do_reconfiguration_reply(message)?.0)
                }
                action => bail!("unsupported external-FM action: {action}"),
            },
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Evidence {
    pub frame: Outbound,
    pub report: Arc<Report>,
}

impl Evidence {
    pub fn decode(node: usize, message: &Message) -> Result<Self> {
        Ok(Self {
            frame: Outbound {
                node,
                message: message.clone(),
            },
            report: Arc::new(Report::decode(message)?),
        })
    }

    pub async fn receive(
        node: usize,
        link: &Link,
        mut incoming: Incoming,
    ) -> Result<(Self, Option<DeferredReply<NodeUpAck>>)> {
        let (report, reply) = match incoming.bootstrap_method() {
            Some(BootstrapMethod::NodeUp) => {
                let (body, reply) = incoming
                    .reply
                    .take()
                    .context("missing original NodeUp reply context")?
                    .prepare_node_up(link)
                    .await
                    .map_err(anyhow::Error::msg)?;
                (Report::NodeUp(body), Some(reply))
            }
            Some(_) => bail!("unexpected correlated native request"),
            None => {
                ensure!(incoming.reply.is_none(), "unexpected correlated report");
                (Report::from_link(&incoming, link)?, None)
            }
        };
        Ok((
            Self {
                frame: Outbound {
                    node,
                    message: incoming.message,
                },
                report: Arc::new(report),
            },
            reply,
        ))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Delivery {
    pub node: usize,
    generation: GenerationHeader,
    command: Arc<Command>,
}

// Keep the typed request and the standalone State encoder paired. Only the
// original NodeUp invocation can carry its correlated acknowledgement.
macro_rules! commands {
    ($($variant:ident($body:ty) => $request:ident, $encode:ident;)*) => {
        #[derive(Debug, PartialEq)]
        pub(crate) enum Command {
            NodeUpAck(NodeUpAck),
            $($variant($body),)*
        }

        impl Delivery {
            pub fn new(node: usize, generation: GenerationHeader, command: Command) -> Result<Self> {
                match &command {
                    Command::NodeUpAck(_) => (),
                    $(Command::$variant(body) => NodeRequest::$request(body, &generation)
                        .and_then(|request| request.validate()).map_err(anyhow::Error::msg)?,)*
                }
                Ok(Self { node, generation, command: Arc::new(command) })
            }

            pub fn name(&self) -> &'static str {
                match self.command.as_ref() {
                    Command::NodeUpAck(_) => "NodeUpAck",
                    $(Command::$variant(_) => stringify!($variant),)*
                }
            }

            pub fn message(&self) -> Result<Message> {
                Ok(match self.command.as_ref() {
                    Command::NodeUpAck(body) => node_up_ack_message(body, &self.generation)?,
                    $(Command::$variant(body) => $encode(body, &self.generation)?,)*
                })
            }

            pub async fn send(self, link: &Link, reply: Option<DeferredReply<NodeUpAck>>) -> Result<()> {
                match (self.command.as_ref(), reply) {
                    (Command::NodeUpAck(body), Some(reply)) => {
                        ensure!(reply.send(body.clone(), self.generation).await.map_err(anyhow::Error::msg)?
                            == ReplyOutcome::HandedOff, "NodeUp retired before acknowledgement");
                    }
                    $((Command::$variant(body), None) => {
                        let request = NodeRequest::$request(body, &self.generation).map_err(anyhow::Error::msg)?;
                        NodeClient::new(link).map_err(anyhow::Error::msg)?
                            .send(request).await.map_err(anyhow::Error::msg)?;
                    })*
                    _ => bail!("wrong correlated native reply context"),
                }
                Ok(())
            }
        }
    };
}

commands! {
    AddPrimary(AddPrimary) => add_primary, add_primary_message;
    AddReplica(AddReplica) => add_replica, add_replica_message;
    RemoveReplica(RemoveReplica) => remove_replica, remove_replica_message;
    DeleteReplica(DeleteReplica) => delete_replica, delete_replica_message;
    DoReconfiguration(DoReconfiguration) => do_reconfiguration, do_reconfiguration_message;
    ReplicaUpReply(ReplicaUp) => replica_up_reply, replica_up_reply_message;
    ReplicaEndpointUpdatedReply(AddInstanceReply) => replica_endpoint_updated_reply, replica_endpoint_updated_reply_message;
    ChangeConfigurationReply(FailoverUnitReply) => change_configuration_reply, change_configuration_reply_message;
    ServiceTypeNotificationReply(ServiceTypeNotificationReply) => service_type_notification_reply, service_type_notification_reply_message;
    ServiceTypeEnabledReply(ServiceTypeUpdateReply) => service_type_enabled_reply, service_type_enabled_reply_message;
    ServiceTypeDisabledReply(ServiceTypeUpdateReply) => service_type_disabled_reply, service_type_disabled_reply_message;
}

impl Delivery {
    pub fn is_add_replica(&self) -> bool {
        matches!(self.command.as_ref(), Command::AddReplica(_))
    }
}

impl TryFrom<Delivery> for Outbound {
    type Error = anyhow::Error;

    fn try_from(delivery: Delivery) -> Result<Self> {
        Ok(Self {
            node: delivery.node,
            message: delivery.message()?,
        })
    }
}
