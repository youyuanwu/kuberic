use std::{fs, net::Ipv4Addr, path::PathBuf, time::Duration};

use crate::{
    fm as support,
    process::{
        assert_application_stopped, binaries, crash, reap, reserve, stage_gated_package, start,
        start_with_args, terminate,
    },
};
use fube_local_host::process::OwnedApp;
use kuberic_node::{Lifetime, Placement};
use serde_json::Value;
use tokio::time::Instant;

pub struct Cluster {
    pub fm: OwnedApp,
    pub nodes: Vec<OwnedApp>,
    pub configs: Vec<kuberic_node::Config>,
    controls: tempfile::TempDir,
    root: tempfile::TempDir,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Startup {
    Normal,
    HoldRegistration(usize),
    ExitZero(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pair {
    pub placement: Placement,
    pub host: u32,
    pub application: u64,
}

impl Pair {
    fn check_owner(&self) {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.application)).unwrap();
        let mut fields = stat[stat.rfind(')').unwrap() + 1..].split_whitespace();
        assert!(!matches!(fields.next(), Some("Z" | "X")), "{self:?}");
        assert_eq!(
            fields.next().unwrap().parse::<u32>().unwrap(),
            self.host,
            "{self:?}"
        );
        assert_eq!(
            fields.next().unwrap().parse::<u64>().unwrap(),
            self.application
        );
    }

    pub(super) fn assert_drained(&self) {
        assert_application_stopped(self.application);
        for entry in fs::read_dir("/proc").unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
                continue;
            }
            let stat = match fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(3) =>
                {
                    continue
                }
                Err(error) => panic!("checking application group: {error}"),
            };
            let end = stat.iter().rposition(|byte| *byte == b')').unwrap();
            let mut fields = std::str::from_utf8(&stat[end + 1..])
                .unwrap()
                .split_whitespace();
            let state = fields.next().unwrap();
            let group = fields.nth(1).unwrap().parse::<i64>().unwrap();
            assert!(
                group != self.application as i64 || matches!(state, "Z" | "X"),
                "live member of {self:?}"
            );
        }
    }

    pub fn crash_host(&self) {
        self.check_owner();
        crash(self.host.into());
    }

    pub fn crash_application(&self) {
        self.check_owner();
        crash(self.application);
    }
}

impl Cluster {
    pub fn start() -> Self {
        Self::start_with_timeout(Duration::from_secs(30))
    }

    pub fn start_with_timeout(timeout: Duration) -> Self {
        Self::launch(timeout, Lifetime::FixedNode, Startup::Normal)
    }

    pub fn start_pairs(startup: Startup) -> Self {
        Self::launch(Duration::from_secs(30), Lifetime::DisposablePair, startup)
    }

    fn launch(timeout: Duration, lifetime: Lifetime, startup: Startup) -> Self {
        let binaries = binaries();
        let root = tempfile::tempdir().unwrap();
        let package = stage_gated_package(root.path(), &binaries.app);
        let controls = tempfile::Builder::new()
            .prefix("kuberic-qualification-")
            .tempdir_in("/tmp")
            .unwrap();

        let mut config = support::config();
        config.schema_version = lifetime as u32;
        config.deployment = uuid::Uuid::new_v4().to_string();
        config.partition = uuid::Uuid::new_v4().to_string();
        config.fm.address = reserve(Ipv4Addr::LOCALHOST);
        config.operation_timeout_ms = timeout.as_millis().try_into().unwrap();
        config.shutdown_timeout_ms = 30_000;
        config.retry_interval_ms = 1_000;
        for node in &mut config.nodes {
            node.address = reserve(*node.address.ip());
        }
        if let Startup::ExitZero(index) = startup {
            let ip = config.nodes[index].address.ip();
            fs::write(controls.path().join(format!("exit-zero-{ip}")), b"").unwrap();
        }
        config.validate().unwrap();
        let path = root.path().join("fm.json");
        fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let fm = match lifetime {
            Lifetime::FixedNode => start(&binaries.fm, &path),
            Lifetime::DisposablePair => {
                start_with_args(&binaries.fm, &path, &["--pair-events-stdin"])
            }
        };
        let configs: Vec<_> = config.nodes.iter().enumerate().map(|(index, placement)| {
            kuberic_node::Config {
                authority: None,
                schema_version: config.schema_version,
                replacement: None,
                deployment: config.deployment.clone(),
                name: format!("node{}", index + 1),
                node: placement.clone(),
                fm: config.fm.clone(),
                peers: config.nodes.iter().enumerate()
                    .filter(|(peer, _)| *peer != index)
                    .map(|(_, peer)| peer.clone())
                    .collect(),
                partition: config.partition.clone(),
                target: 3,
                minimum: 2,
                package: package.clone(),
                application: config.service.application.clone(),
                package_version_instance: config.service.package_version_instance,
                parameters: vec![
                    ("TargetReplicaSetSize".into(), "3".into()),
                    ("MinReplicaSetSize".into(), "2".into()),
                    ("Arguments".into(), format!(
                        "--kuberic-test-control-root {} --stateful-lifecycle --data-replicator --replication-listen {}:0 --service-listen {}:0{}",
                        controls.path().display(), placement.address.ip(), placement.address.ip(),
                        if startup == Startup::HoldRegistration(index) { " --block-registration" } else { "" }
                    )),
                ],
                run_directory: root.path().join(format!("node{}", index + 1)),
                startup_timeout_ms: 30_000,
                shutdown_timeout_ms: 20_000,
                remote_replica_progress_query_wait_ms: 30_000,
            }
        }).collect();
        let mut nodes = Vec::new();
        for (index, node) in configs.iter().enumerate() {
            node.validate().unwrap();
            let path = root.path().join(format!("node{index}.json"));
            fs::write(&path, serde_json::to_vec(node).unwrap()).unwrap();
            nodes.push(match lifetime {
                Lifetime::FixedNode => start(&binaries.node, &path),
                Lifetime::DisposablePair => {
                    start_with_args(&binaries.node, &path, &["--pair-events-stdin"])
                }
            });
        }
        Self {
            fm,
            nodes,
            configs,
            controls,
            root,
        }
    }

    pub fn node_status(&self, node: usize) -> Value {
        serde_json::from_slice(
            &fs::read(self.configs[node].run_directory.join("status.json")).unwrap(),
        )
        .unwrap()
    }

    pub fn pair(&self, index: usize) -> Pair {
        let config = &self.configs[index];
        let status = self.node_status(index);
        assert_eq!(status["deployment"], config.deployment);
        assert_eq!(
            status["node"],
            serde_json::to_value(&config.node.identity).unwrap()
        );
        if !status["replica_id"].is_null() {
            assert_eq!(status["replica_id"], config.node.replica_id);
            assert_eq!(status["replica_instance"], config.node.replica_instance);
        }
        let pair = Pair {
            placement: config.node.clone(),
            host: self.nodes[index].pid(),
            application: status["application_pid"].as_u64().unwrap(),
        };
        pair.check_owner();
        pair
    }

    pub fn confirm_termination(
        &mut self,
        index: usize,
        pair: &Pair,
        epoch: i64,
    ) -> kuberic_fm::PairTermination {
        let host = self.nodes[index].status();
        assert_eq!(host.pid, pair.host);
        assert!(host.reaped && host.group_drained);
        let config = &self.configs[index];
        assert_eq!(config.node, pair.placement);
        pair.assert_drained();
        let receipt = kuberic_fm::PairTermination {
            deployment: config.deployment.clone(),
            partition: config.partition.clone(),
            placement: pair.placement.clone(),
            configuration_epoch: epoch,
            host_pid: pair.host,
            application_pid: pair.application.try_into().unwrap(),
        };
        let mut frame = serde_json::to_vec(&receipt).unwrap();
        frame.push(b'\n');
        self.fm.command(&frame).unwrap();
        receipt
    }

    pub async fn replace_pair(
        &mut self,
        index: usize,
        predecessor: kuberic_fm::PairTermination,
        removal_epoch: i64,
    ) {
        assert!(self.nodes[index].status().reaped);
        let mut request = serde_json::to_vec(&kuberic_fm::PairEvent::Replace {
            predecessor: predecessor.clone(),
            removal_epoch,
            ip: None,
        })
        .unwrap();
        request.push(b'\n');
        self.fm.command(&request).unwrap();
        let status = self.until("restoring").await;
        let assignment: kuberic_fm::PairReplacement =
            serde_json::from_value(status["pair_replacement"].clone()).unwrap();
        assert_eq!(assignment.predecessor, predecessor);
        assert_eq!(assignment.removal_epoch, removal_epoch);
        let mut frame = serde_json::to_vec(&assignment).unwrap();
        frame.push(b'\n');
        for (slot, host) in self.nodes.iter_mut().enumerate() {
            if slot != index {
                host.command(&frame).unwrap();
            }
        }
        let config = &mut self.configs[index];
        assert_eq!(config.node, predecessor.placement);
        config.node = assignment.replacement.clone();
        config.peers = assignment.survivors.to_vec();
        config.replacement = Some(Box::new(assignment));
        let name = format!("node{index}-instance-{}", config.node.identity.instance);
        config.run_directory = self.root.path().join(&name);
        assert!(!config.run_directory.exists());
        config.validate().unwrap();
        let path = self.root.path().join(format!("{name}.json"));
        fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
        self.nodes[index] = start_with_args(&binaries().node, &path, &["--pair-events-stdin"]);
    }

    pub async fn until_registration_held(&mut self, index: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.configs[index]
                .run_directory
                .join("status.json")
                .is_file()
                && self.node_status(index)["runtime_root"].is_string()
                && self.work(index).join("local-registration.held").is_file()
            {
                assert_eq!(self.node_status(index)["registered"], false);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "registration barrier: {}",
                self.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn work(&self, node: usize) -> PathBuf {
        let status = self.node_status(node);
        let root = PathBuf::from(status["runtime_root"].as_str().unwrap());
        assert!(root.starts_with(self.configs[node].run_directory.join("hosting")));
        root.join("deployment/HostingLocalStatefulApp_App1/work")
    }

    pub fn hold_next_copy(&self, node: usize) {
        fs::write(
            self.controls
                .path()
                .join(format!("copy-{}", self.configs[node].node.address.ip())),
            b"hold actual fresh-host copy",
        )
        .unwrap();
    }

    pub async fn until_node(
        &mut self,
        node: usize,
        description: &str,
        ready: impl Fn(&Value) -> bool,
    ) -> Value {
        let config = self.configs[node].clone();
        self.until_status(description, |_| {
            if !config.run_directory.join("status.json").is_file() {
                return false;
            }
            let status = serde_json::from_slice(
                &fs::read(config.run_directory.join("status.json")).unwrap(),
            )
            .unwrap();
            ready(&status)
        })
        .await;
        self.node_status(node)
    }

    pub async fn until_failed(&mut self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.status() {
                if status["phase"] == "control_unknown" {
                    assert!(status["error"].is_string(), "{}", self.diagnostics());
                    return status;
                }
                assert!(status["error"].is_null(), "{}", self.diagnostics());
            }
            if let Some(exit) = self.fm.observed_exit().unwrap() {
                assert!(
                    !exit.success(),
                    "FM unexpectedly succeeded: {}",
                    self.diagnostics()
                );
                assert_eq!(self.fm.cleanup().unwrap()["forced"], false);
                let status = self.status().expect("exited FM omitted status");
                assert_eq!(status["phase"], "control_unknown", "{}", self.diagnostics());
                assert!(status["error"].is_string(), "{}", self.diagnostics());
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "FM refusal deadline: {}",
                self.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn cleanup_failed(&mut self) {
        self.cleanup_failed_except(None).await;
    }

    pub async fn cleanup_failed_except(&mut self, crashed: Option<usize>) {
        assert_eq!(self.status().unwrap()["phase"], "control_unknown");
        assert!(!reap(&mut self.fm).await.success());
        for (index, node) in self.nodes.iter().enumerate() {
            if crashed != Some(index) {
                terminate(node);
            }
        }
        for (index, node) in self.nodes.iter_mut().enumerate() {
            if crashed == Some(index) {
                assert!(node.status().reaped);
                continue;
            }
            let exit = reap(node).await;
            let status: Value = serde_json::from_slice(
                &fs::read(self.configs[index].run_directory.join("status.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["stage"], "stopped", "{status}");
            assert_eq!(
                exit.success(),
                status["cleanup"]["clean"].as_bool().unwrap(),
                "{status}"
            );
            for field in ["store_closed", "channels_closed"] {
                assert_eq!(status["cleanup"][field], true, "{status}");
            }
            if status["cleanup"]["clean"] == true {
                assert_eq!(status["cleanup"]["application_cleaned"], true, "{status}");
                assert_eq!(status["cleanup"]["executor_closed"], true, "{status}");
            } else {
                assert!(status["cleanup"]["error"].is_string(), "{status}");
                eprintln!(
                    "blocked native shutdown did not certify lifecycle completion: {}",
                    status["cleanup"]
                );
            }
            assert_eq!(status["control_unknown"], true, "{status}");
            assert!(status["cleanup"]["control_error"].is_string(), "{status}");
            eprintln!(
                "owned local shutdown with unacknowledged failed-session reports: node={index}, pending={}",
                status["cleanup"]["pending_work"]
            );
            assert!(!std::path::Path::new("/proc")
                .join(status["application_pid"].as_u64().unwrap().to_string())
                .exists());
            assert!(!PathBuf::from(status["runtime_root"].as_str().unwrap()).exists());
        }
    }

    pub fn status(&self) -> Option<Value> {
        self.fm
            .logs()
            .iter()
            .rev()
            .filter(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str::<Value>(line).expect("valid FM JSON event"))
            .find(|event| event["event"] == "status")
            .map(|event| event["status"].clone())
    }

    pub fn diagnostics(&self) -> String {
        format!(
            "FM={:?}; nodes={:?}",
            self.fm.logs(),
            self.nodes.iter().map(OwnedApp::logs).collect::<Vec<_>>()
        )
    }

    pub async fn until(&mut self, phase: &str) -> Value {
        self.until_status(phase, |status| status["phase"] == phase)
            .await
    }

    pub async fn until_status(
        &mut self,
        description: &str,
        ready: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.status() {
                assert!(status["error"].is_null(), "{}", self.diagnostics());
                if ready(&status) {
                    return status;
                }
            }
            self.fm
                .check_alive()
                .unwrap_or_else(|error| panic!("{error}: {}", self.diagnostics()));
            for node in &mut self.nodes {
                if node.status().reaped {
                    continue;
                }
                node.check_alive()
                    .unwrap_or_else(|error| panic!("{error}: {:?}", node.logs()));
            }
            assert!(
                Instant::now() < deadline,
                "FM {description} deadline: {}",
                self.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
