use std::{
    fs,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::Path,
    process::{Child, Command, Stdio},
};

use kuberic_tests::process::{
    application, assert_application_stopped, crash_application, finish,
    fm::{Cluster, Startup},
    reap, terminate, wait_application_stopped, wait_replicated,
};
use serde_json::Value;

#[tokio::test]
async fn real_fm_and_fube_nodes_create_serve_delete_and_join_owned_processes() {
    lifecycle(Cluster::start(), Fault::None).await;
}

#[tokio::test]
async fn disposable_pairs_preserve_normal_native_deletion_and_cleanup() {
    lifecycle(Cluster::start_pairs(Startup::Normal), Fault::None).await;
}

#[tokio::test]
async fn disposable_pair_unexpected_zero_exit_is_not_normal_cleanup() {
    let mut cluster = Cluster::start_pairs(Startup::ExitZero(1));
    assert_eq!(reap(&mut cluster.nodes[1]).await.code(), Some(1));
    let status = cluster.node_status(1);
    assert_eq!(status["cleanup"]["clean"], false, "{status}");
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("application exited"),
        "{status}"
    );
    assert_eq!(status["host_replacement_count"], 0);
    cluster.until_failed().await;
    cluster.cleanup_failed_except(Some(1)).await;
}

#[tokio::test]
async fn disposable_pair_host_death_stops_child_during_registration_and_serving() {
    pair_loss(PairFault::Host, Startup::HoldRegistration(1), 1).await;
    pair_loss(PairFault::Host, Startup::Normal, 1).await;
    pair_loss(PairFault::Host, Startup::Normal, 0).await;
}

#[tokio::test]
async fn disposable_pair_child_death_stops_host_during_registration_and_serving() {
    pair_loss(PairFault::Application, Startup::HoldRegistration(1), 1).await;
    pair_loss(PairFault::Application, Startup::Normal, 1).await;
    pair_loss(PairFault::Application, Startup::Normal, 0).await;
}

enum PairFault {
    Host,
    Application,
}

#[tokio::test]
async fn disposable_pair_empty_rebuild_cannot_vote_during_copy_and_can_later_lead() {
    rebuild(false).await;
}

#[tokio::test]
async fn disposable_pair_loss_during_copy_blocks_without_admitting_the_idle() {
    rebuild(true).await;
}

async fn rebuild(interrupt_copy: bool) {
    let mut cluster = Cluster::start_pairs(Startup::Normal);
    let initial = cluster.until("serving").await;
    let endpoint = initial["service_endpoint"].as_str().unwrap();
    assert!(application(endpoint, "write").await.starts_with("OK"));
    wait_replicated(endpoint).await;
    for victim in [0, 1] {
        let before = cluster.until("serving").await;
        let lost = cluster.pair(victim);
        lost.crash_host();
        assert_eq!(reap(&mut cluster.nodes[victim]).await.signal(), Some(9));
        wait_application_stopped(lost.application).await;
        let receipt = cluster.confirm_termination(
            victim,
            &lost,
            before["configuration_epoch"].as_i64().unwrap(),
        );
        let degraded = cluster.until("degraded").await;
        let endpoint = degraded["service_endpoint"].as_str().unwrap();
        if victim == 1 {
            assert_eq!(
                degraded["primary_node_id"],
                cluster.configs[0].node.identity.id
            );
            assert!(application(endpoint, "read")
                .await
                .contains("value=continued"));
            assert!(application(endpoint, "write-final").await.starts_with("OK"));
        }
        cluster.hold_next_copy(victim);
        cluster
            .replace_pair(
                victim,
                receipt.clone(),
                degraded["configuration_epoch"].as_i64().unwrap(),
            )
            .await;
        let idle = cluster
            .until_node(victim, "fresh pair copying", |status| {
                status["replica_role"] == 2
                    && status["runtime_root"].as_str().is_some_and(|root| {
                        Path::new(root)
                            .join("deployment/HostingLocalStatefulApp_App1/work/local-copy.held")
                            .exists()
                    })
            })
            .await;
        let fresh = cluster.pair(victim);
        assert_ne!(fresh.host, lost.host);
        assert_ne!(fresh.application, lost.application);
        assert!(fresh.placement.identity.instance > lost.placement.identity.instance);
        assert!(fresh.placement.replica_id > lost.placement.replica_id);
        assert_eq!(idle["replica_role"], 2);
        assert_eq!(idle["local_configuration_complete"], false);
        assert_eq!(
            cluster.status().unwrap()["completed_configuration"],
            degraded["completed_configuration"]
        );
        let data: Value = serde_json::from_str(&application(endpoint, "state").await).unwrap();
        let peer = data["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["replica"] == idle["replica_id"])
            .unwrap();
        assert_eq!(peer["building"], true);
        assert_eq!(peer["configured"], false);
        if interrupt_copy {
            let assignment = cluster.status().unwrap()["pair_replacement"].clone();
            assert_eq!(
                assignment["replacement"],
                serde_json::to_value(&fresh.placement).unwrap()
            );
            fresh.crash_host();
            assert_eq!(reap(&mut cluster.nodes[victim]).await.signal(), Some(9));
            wait_application_stopped(fresh.application).await;
            let blocked = cluster.until_failed().await;
            assert!(blocked["service_endpoint"].is_null());
            assert_eq!(blocked["pair_replacement"], assignment);
            assert!(
                blocked["error"].as_str().unwrap().contains(&format!(
                    "replacement replica {}/{} on {}",
                    fresh.placement.replica_id,
                    fresh.placement.replica_instance,
                    fresh.placement.identity.id
                )),
                "{blocked}"
            );
            assert_eq!(
                blocked["completed_configuration"],
                degraded["completed_configuration"]
            );
            cluster.cleanup_failed_except(Some(victim)).await;
            return;
        }
        fs::write(cluster.work(victim).join("local-copy.release"), b"release").unwrap();
        let admitted = cluster.until("serving").await;
        assert_eq!(
            admitted["completed_configuration"]["members"]
                .as_object()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            admitted["completed_configuration"]["members"][&fresh.placement.identity.id]
                ["replica_id"],
            fresh.placement.replica_id
        );
        assert_eq!(admitted["service_endpoint"], endpoint);
        // A delayed supervisor frame must not retire the new owner of the slot.
        let mut delayed = serde_json::to_vec(&receipt).unwrap();
        delayed.push(b'\n');
        cluster.fm.command(&delayed).unwrap();
        if victim == 0 {
            assert!(application(endpoint, "write-more").await.starts_with("OK"));
        } else {
            assert!(application(endpoint, "read").await.contains("value=final"));
        }
        wait_replicated(endpoint).await;
    }
    shutdown(cluster).await;
}

async fn pair_loss(fault: PairFault, startup: Startup, victim: usize) {
    let mut cluster = Cluster::start_pairs(startup);
    let before = if startup == Startup::HoldRegistration(victim) {
        cluster.until_registration_held(victim).await;
        None
    } else {
        let status = cluster.until("serving").await;
        let endpoint = status["service_endpoint"].as_str().unwrap().to_owned();
        assert!(application(&endpoint, "write").await.starts_with("OK"));
        wait_replicated(&endpoint).await;
        let survivors = (0..3)
            .filter(|index| *index != victim)
            .map(|index| (index, cluster.pair(index)))
            .collect::<Vec<_>>();
        Some((status, survivors))
    };
    let pair = cluster.pair(victim);
    match fault {
        PairFault::Host => {
            pair.crash_host();
            assert_eq!(reap(&mut cluster.nodes[victim]).await.signal(), Some(9));
            wait_application_stopped(pair.application).await;
            assert!(cluster.node_status(victim)["cleanup"].is_null());
        }
        PairFault::Application => {
            let mut helper = GroupHelper::join(pair.application);
            pair.crash_application();
            let exit = reap(&mut cluster.nodes[victim]).await;
            assert_eq!(exit.code(), Some(1), "{pair:?}: {}", cluster.diagnostics());
            assert!(helper.0.try_wait().unwrap().is_some());
            assert!(!Path::new(&format!("/proc/{}", pair.application)).exists());
            let status = cluster.node_status(victim);
            assert_eq!(status["stage"], "stopped", "{status}");
            assert_eq!(status["cleanup"]["clean"], false, "{status}");
            assert!(
                status["error"]
                    .as_str()
                    .unwrap()
                    .contains("application exited"),
                "{status}"
            );
            assert_eq!(status["application_pid"], pair.application);
            assert_eq!(status["host_replacement_count"], 0);
        }
    }
    let Some((before, survivors)) = before else {
        assert!(cluster.until_failed().await["service_endpoint"].is_null());
        cluster.cleanup_failed_except(Some(victim)).await;
        return;
    };
    let primary_lost = before["primary_node_id"] == pair.placement.identity.id;
    if primary_lost {
        assert!(
            tokio::net::TcpStream::connect(before["service_endpoint"].as_str().unwrap())
                .await
                .is_err()
        );
    }
    let waiting = cluster.until("awaiting_termination").await;
    assert!(waiting["service_endpoint"].is_null());
    assert_eq!(
        waiting["completed_configuration"],
        before["completed_configuration"]
    );
    let epoch = before["configuration_epoch"].as_i64().unwrap();
    cluster.confirm_termination(victim, &pair, epoch);
    let after = cluster.until("degraded").await;
    assert!(after["configuration_epoch"].as_i64().unwrap() > epoch);
    assert_eq!(
        after["primary_node_id"] != before["primary_node_id"],
        primary_lost
    );
    if !primary_lost {
        assert_eq!(after["service_endpoint"], before["service_endpoint"]);
    }
    let members = after["completed_configuration"]["members"]
        .as_object()
        .unwrap();
    assert_eq!(members.len(), 2);
    for (index, original) in &survivors {
        assert_eq!(&cluster.pair(*index), original);
        let id = &original.placement.identity.id;
        assert_eq!(
            members[id],
            before["completed_configuration"]["members"][id]
        );
    }
    let endpoint = after["service_endpoint"].as_str().unwrap();
    assert!(application(endpoint, "read")
        .await
        .contains("value=acknowledged"));
    let write = application(endpoint, "write-more").await;
    assert!(
        write.starts_with("OK"),
        "{write}: {}",
        cluster.diagnostics()
    );
    assert!(application(endpoint, "read")
        .await
        .contains("value=continued"));

    shutdown(cluster).await;
}

#[tokio::test]
async fn real_primary_application_crash_preserves_data_continues_writes_and_cleans_original_nodes()
{
    lifecycle(Cluster::start(), Fault::Primary).await;
}

#[tokio::test]
async fn real_secondary_application_crashes_rebuild_fresh_replicas_without_changing_primary() {
    lifecycle(Cluster::start(), Fault::Secondary).await;
}

#[tokio::test]
async fn real_secondary_restoration_accepts_successful_forced_predecessor_cleanup() {
    lifecycle(Cluster::start(), Fault::ForcedSecondary).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Primary,
    Secondary,
    ForcedSecondary,
}

struct GroupHelper(Child);

impl GroupHelper {
    fn join(pid: u64) -> Self {
        Self(
            Command::new("/bin/sleep")
                .arg("30")
                .process_group(i32::try_from(pid).unwrap())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for GroupHelper {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().unwrap();
        }
        self.0.wait().unwrap();
    }
}

fn node_status(config: &kuberic_node::Config) -> Value {
    serde_json::from_slice(&fs::read(config.run_directory.join("status.json")).unwrap()).unwrap()
}

async fn lifecycle(mut cluster: Cluster, fault: Fault) {
    let status = cluster.until("serving").await;
    let endpoint = status["service_endpoint"].as_str().unwrap();
    assert!(application(endpoint, "write").await.starts_with("OK"));
    assert!(application(endpoint, "read")
        .await
        .contains("value=acknowledged"));

    if fault == Fault::Primary {
        wait_replicated(endpoint).await;
        let lost = crash_application(&cluster.configs[1]);
        let promoted = cluster
            .until_status("failover", |status| {
                status["phase"] == "serving" && status["primary_node_id"] != "2"
            })
            .await;
        let next = promoted["service_endpoint"].as_str().unwrap();
        assert_ne!(next, endpoint);
        assert!(application(next, "read")
            .await
            .contains("value=acknowledged"));
        let written = application(next, "write-more").await;
        assert!(
            written.starts_with("OK"),
            "{written}; {}",
            cluster.diagnostics()
        );
        assert!(application(next, "read").await.contains("value=continued"));
        assert_application_stopped(lost);
        assert!(tokio::net::TcpStream::connect(endpoint).await.is_err());
        let restored: Value = serde_json::from_slice(
            &fs::read(cluster.configs[1].run_directory.join("status.json")).unwrap(),
        )
        .unwrap();
        assert!(restored["replica_id"].as_i64().unwrap() > cluster.configs[1].node.replica_id);
        assert!(
            restored["replica_instance"].as_i64().unwrap()
                > cluster.configs[1].node.replica_instance
        );
        assert_eq!(restored["retired_applications"][0]["pid"], lost);
        assert_eq!(restored["retired_applications"][0]["reaped"], true);
        assert_eq!(restored["retired_applications"][0]["group_drained"], true);
        assert_eq!(restored["retired_applications"][0]["root_removed"], true);
        wait_replicated(next).await;
        let second_lost = crash_application(&cluster.configs[0]);
        let again = cluster
            .until_status("second restored failover", |status| {
                status["phase"] == "serving" && status["primary_node_id"] == "2"
            })
            .await;
        let next = again["service_endpoint"].as_str().unwrap();
        assert!(application(next, "read").await.contains("value=continued"));
        let written = application(next, "write-final").await;
        assert!(
            written.starts_with("OK"),
            "{written}; {}",
            cluster.diagnostics()
        );
        assert!(application(next, "read").await.contains("value=final"));
        assert_application_stopped(second_lost);
    }

    if matches!(fault, Fault::Secondary | Fault::ForcedSecondary) {
        for (cycle, victim, command, value) in [
            (0, 0, "write-more", "continued"),
            (1, 0, "write-final", "final"),
            (2, 2, "read", "final"),
        ] {
            wait_replicated(endpoint).await;
            let before: Vec<_> = cluster.configs.iter().map(node_status).collect();
            let forced = cycle == 0 && fault == Fault::ForcedSecondary;
            let mut helper = forced
                .then(|| GroupHelper::join(before[victim]["application_pid"].as_u64().unwrap()));
            let lost = crash_application(&cluster.configs[victim]);
            let destination = cluster.configs[victim].clone();
            let restored = cluster
                .until_status("secondary repair", |status| {
                    let fresh = node_status(&destination);
                    status["phase"] == "serving"
                        && fresh["replica_id"].as_i64() > before[victim]["replica_id"].as_i64()
                        && fresh["local_configuration_complete"] == true
                })
                .await;
            assert_eq!(restored["primary_node_id"], "2");
            assert_eq!(restored["service_endpoint"], endpoint);
            assert!(application(endpoint, command).await.starts_with("OK"));
            assert!(application(endpoint, "read")
                .await
                .contains(&format!("value={value}")));
            let fresh = node_status(&destination);
            assert!(
                fresh["replica_instance"].as_i64() > before[victim]["replica_instance"].as_i64()
            );
            assert_eq!(fresh["replica_role"], 3);
            assert_ne!(fresh["runtime_root"], before[victim]["runtime_root"]);
            assert!(!Path::new(before[victim]["runtime_root"].as_str().unwrap()).exists());
            let retired = fresh["retired_applications"]
                .as_array()
                .unwrap()
                .iter()
                .find(|retired| retired["pid"] == lost)
                .unwrap();
            assert_eq!(retired["reaped"], true);
            assert_eq!(retired["group_drained"], true);
            assert_eq!(retired["root_removed"], true);
            assert_eq!(retired["forced"], forced);
            if let Some(helper) = &mut helper {
                assert!(helper.0.try_wait().unwrap().is_some());
            }
            for (index, config) in cluster.configs.iter().enumerate() {
                if index != victim {
                    assert_eq!(
                        node_status(config)["application_pid"],
                        before[index]["application_pid"]
                    );
                }
            }
            assert_application_stopped(lost);
            assert!(!Path::new("/proc").join(lost.to_string()).exists());
        }
    }

    shutdown(cluster).await;
}

pub(super) async fn shutdown(mut cluster: Cluster) {
    terminate(&cluster.fm);
    let status = cluster.until("awaiting_node_shutdown").await;
    assert!(status["service_endpoint"].is_null());
    let live: Vec<_> = cluster
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| (!node.status().reaped).then_some(index))
        .collect();
    assert_eq!(status["deleted_nodes"], live.len());
    for &index in &live {
        terminate(&cluster.nodes[index]);
    }
    for &index in &live {
        finish(&mut cluster.nodes[index]).await;
    }
    finish(&mut cluster.fm).await;
    assert_eq!(cluster.status().unwrap()["phase"], "stopped");
    for index in live {
        let config = &cluster.configs[index];
        let status: Value =
            serde_json::from_slice(&fs::read(config.run_directory.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(status["stage"], "stopped");
        assert_eq!(status["cleanup"]["clean"], true, "{status}");
        let pid = status["application_pid"].as_u64().unwrap();
        assert!(!Path::new("/proc").join(pid.to_string()).exists());
    }
}
