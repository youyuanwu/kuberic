use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    controller as support,
    process::{
        binaries, fm::Pair, stage_package, start, start_with_args, terminate,
        wait_application_stopped,
    },
};
use anyhow::{Context, Result};
use fube_local_host::process::OwnedApp;
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use kube::{
    api::{ListParams, PostParams},
    Api, Client, ResourceExt,
};
use kuberic_operator::{resources, CleanupReceipt, CleanupState, KubericSet, TeardownStage};
use serde_json::Value;
use support::{NAME, NAMESPACE};

pub struct Supervisor {
    client: Client,
    fm_ip: Ipv4Addr,
    executable: PathBuf,
    package: PathBuf,
    pub nodes: BTreeMap<String, OwnedApp>,
    pub configs: BTreeMap<String, kuberic_node::Config>,
    terminating: BTreeSet<String>,
    pub finished: BTreeSet<String>,
    evidence: Arc<support::ProcessEvidence>,
    api: support::api::MockApi,
    root: tempfile::TempDir,
}

impl Supervisor {
    pub fn new(
        client: Client,
        api: support::api::MockApi,
        evidence: Arc<support::ProcessEvidence>,
        fm_ip: Ipv4Addr,
    ) -> Self {
        let binaries = binaries();
        let root = tempfile::tempdir().unwrap();
        let package = stage_package(root.path(), &binaries.app);
        Self {
            client,
            fm_ip,
            executable: binaries.node.clone(),
            package,
            nodes: BTreeMap::new(),
            configs: BTreeMap::new(),
            terminating: BTreeSet::new(),
            finished: BTreeSet::new(),
            evidence,
            api,
            root,
        }
    }

    pub fn diagnostics(&self) -> String {
        format!(
            "{:?}",
            self.nodes
                .iter()
                .map(|(uid, node)| (uid, node.logs()))
                .collect::<Vec<_>>()
        )
    }

    pub async fn tick(&mut self, resource_uid: &str) {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), NAMESPACE);
        let maps: Api<ConfigMap> = Api::namespaced(self.client.clone(), NAMESPACE);
        let parent = Api::<KubericSet>::namespaced(self.client.clone(), NAMESPACE)
            .get(NAME)
            .await
            .unwrap();
        let cohort = parent.status.as_ref().and_then(|status| status.cohort());
        for pod in pods
            .list(&ListParams::default().labels(&format!("{}={resource_uid}", resources::SET_UID)))
            .await
            .unwrap()
        {
            let uid = pod.uid().unwrap();
            if self.finished.contains(&uid) {
                if pod.metadata.deletion_timestamp.is_some() && pod.finalizers().is_empty() {
                    let status = parent.status.as_ref().unwrap();
                    assert!(
                        status
                            .teardown
                            .as_ref()
                            .is_some_and(|t| t.cleanup_confirmed.contains(&uid))
                            || status.pair_retirement.as_ref().is_some_and(|r| r
                                .predecessor
                                .pod_uid
                                == uid
                                && r.removal_epoch.is_some()
                                && !r.vacated)
                    );
                    self.api
                        .finalize(NAMESPACE, support::api::Kind::Pod, &pod.name_any(), &uid);
                }
                continue;
            }
            if pod.metadata.deletion_timestamp.is_some() {
                if parent.spec.disposable_pairs && !self.nodes.contains_key(&uid) {
                    assert!(pod.finalizers().is_empty());
                    self.api
                        .finalize(NAMESPACE, support::api::Kind::Pod, &pod.name_any(), &uid);
                    continue;
                }
                let cohort = cohort.as_ref().expect("exact cohort before Pod deletion");
                assert!(parent
                    .status
                    .as_ref()
                    .unwrap()
                    .teardown
                    .as_ref()
                    .is_some_and(|teardown| teardown.stage == TeardownStage::Pods));
                let index = cohort
                    .bindings
                    .iter()
                    .position(|binding| binding.pod_uid == uid)
                    .unwrap();
                let child = self
                    .nodes
                    .get_mut(&uid)
                    .expect("original owned node process");
                if self.terminating.insert(uid.clone()) {
                    terminate(child);
                }
                if let Some(exit) = child.observed_exit().unwrap() {
                    let config = self.configs.get(&uid).unwrap();
                    match cleanup_receipt(child, config, exit) {
                        Ok(receipt) => {
                            self.evidence
                                .publish(cohort, index, CleanupState::Complete(receipt))
                                .await;
                        }
                        Err(error) => {
                            self.evidence
                                .publish(cohort, index, CleanupState::Failed(format!("{error:#}")))
                                .await;
                        }
                    }
                    self.finished.insert(uid);
                }
                continue;
            }
            if pod
                .status
                .as_ref()
                .and_then(|status| status.pod_ip.as_ref())
                .is_none()
            {
                let slot: u8 = pod.name_any().rsplit('-').next().unwrap().parse().unwrap();
                // The bound discovery address (127.99.x.y) isolates concurrent lifecycles.
                let [_, _, x, y] = self.fm_ip.octets();
                let ip = Ipv4Addr::new(127, 100 + slot, x, y);
                support::publish_ip(&self.client, &pod, &ip.to_string(), true).await;
                continue;
            }
            if self.nodes.contains_key(&uid) {
                continue;
            }
            let config = pod
                .spec
                .as_ref()
                .unwrap()
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|volume| volume.name == "config")
                .and_then(|volume| volume.config_map.as_ref())
                .unwrap();
            let map = maps.get(&config.name).await.unwrap();
            let Some(json) = map.data.as_ref().and_then(|data| data.get("node.json")) else {
                continue;
            };
            assert_eq!(map.immutable, Some(true));
            let mut config: kuberic_node::Config = serde_json::from_str(json).unwrap();
            config.validate().unwrap();
            assert_eq!(config.run_directory.file_name().unwrap(), uid.as_str());
            assert_eq!(
                config.package.to_str(),
                Some(parent.spec.package_path.as_str())
            );
            let stored =
                serde_json::to_string(&parent).unwrap() + &serde_json::to_string(&map).unwrap();
            assert!(
                !stored.contains(self.root.path().to_str().unwrap()),
                "host fixture paths leaked into Kubernetes objects"
            );
            let relative = config
                .run_directory
                .strip_prefix(resources::RUN_ROOT)
                .unwrap()
                .to_path_buf();
            config.run_directory = self.root.path().join("run").join(relative);
            config.package = self.package.clone();
            // Kubernetes stays in-process in this fixture; the child drives only
            // native execution. Watch and real-Pod tests cover API observation.
            config.authority = None;
            if parent.spec.disposable_pairs {
                if let Some(pair) = self
                    .evidence
                    .assignment
                    .lock()
                    .await
                    .as_ref()
                    .filter(|pair| pair.replacement == config.node)
                {
                    let mut frame = serde_json::to_vec(pair).unwrap();
                    frame.push(b'\n');
                    for survivor in &pair.survivors {
                        let (survivor_uid, _) = self
                            .configs
                            .iter()
                            .find(|(_, config)| config.node == *survivor)
                            .unwrap();
                        self.nodes
                            .get_mut(survivor_uid)
                            .unwrap()
                            .command(&frame)
                            .unwrap();
                    }
                    config.replacement = Some(Box::new(pair.clone()));
                }
            }
            config.validate().unwrap();
            fs::create_dir_all(config.run_directory.parent().unwrap()).unwrap();
            let path = self.root.path().join(format!("{uid}.json"));
            fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
            let child = if parent.spec.disposable_pairs {
                start_with_args(&self.executable, &path, &["--pair-events-stdin"])
            } else {
                start(&self.executable, &path)
            };
            self.nodes.insert(uid.clone(), child);
            self.configs.insert(uid, config);
        }
        for (uid, node) in &mut self.nodes {
            if self.finished.contains(uid) || self.terminating.contains(uid) {
                continue;
            }
            if parent.spec.disposable_pairs {
                if node.observed_exit().unwrap().is_none() {
                    continue;
                }
                let config = &self.configs[uid];
                let status: Value = serde_json::from_slice(
                    &fs::read(config.run_directory.join("status.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(status["deployment"], config.deployment);
                assert_eq!(
                    status["node"],
                    serde_json::to_value(&config.node.identity).unwrap()
                );
                let pair = Pair {
                    placement: config.node.clone(),
                    host: node.pid(),
                    application: status["application_pid"].as_u64().unwrap(),
                };
                node.cleanup().unwrap();
                assert!(node.status().reaped && node.status().group_drained);
                wait_application_stopped(pair.application).await;
                pair.assert_drained();
                let mut failed = pods.get(&config.name).await.unwrap();
                assert_eq!(failed.uid().as_ref(), Some(uid));
                let status = failed.status.as_mut().unwrap();
                status.phase = Some("Failed".into());
                status.conditions = None;
                pods.replace_status(&config.name, &PostParams::default(), &failed)
                    .await
                    .unwrap();
                let mut exit = self.evidence.exit.lock().await;
                assert!(exit.is_none(), "concurrent pair failure");
                *exit = Some(kuberic_operator::PairExit {
                    container_id: None,
                    pod_uid: uid.clone(),
                    placement: pair.placement,
                    host_pid: pair.host,
                    application_pid: pair.application.try_into().unwrap(),
                });
                self.finished.insert(uid.clone());
                continue;
            }
            node.check_alive()
                .unwrap_or_else(|error| panic!("{error}: {:?}", node.logs()));
        }
    }
}

fn cleanup_receipt(
    child: &mut OwnedApp,
    config: &kuberic_node::Config,
    exit: std::process::ExitStatus,
) -> Result<CleanupReceipt> {
    let cleanup = child.cleanup()?;
    let status: Value =
        serde_json::from_slice(&fs::read(config.run_directory.join("status.json"))?)?;
    let pid = status["application_pid"]
        .as_u64()
        .context("missing original application PID")?;
    let receipt = CleanupReceipt {
        node_reaped: child.status().reaped && cleanup["reaped"] == true,
        node_exit_success: exit.success(),
        application_reaped: status["cleanup"]["application_cleaned"] == true
            && !Path::new("/proc").join(pid.to_string()).exists(),
        resources_joined: child.status().group_drained
            && status["stage"] == "stopped"
            && status["cleanup"]["clean"] == true
            && status["cleanup"]["executor_closed"] == true
            && status["cleanup"]["store_closed"] == true
            && status["cleanup"]["channels_closed"] == true,
        forced: cleanup["forced"]
            .as_bool()
            .context("missing owned group cleanup result")?,
    };
    receipt.validate()?;
    Ok(receipt)
}
