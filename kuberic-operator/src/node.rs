use std::{
    fs,
    path::Path,
    process::{Command, ExitStatus},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use fube_local_host::process::OwnedApp;
use kuberic_node::Config;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    signal::unix::{signal, Signal, SignalKind},
    time::Instant,
};

use crate::CleanupReceipt;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub resource_uid: String,
    pub deployment: String,
    pub pod_uid: String,
    pub node_id: String,
    pub node_reaped: bool,
    pub node_exit_success: bool,
    pub application_reaped: bool,
    pub resources_joined: bool,
    pub forced: bool,
}

impl Report {
    pub fn receipt(&self) -> Result<CleanupReceipt> {
        let receipt = CleanupReceipt {
            node_reaped: self.node_reaped,
            node_exit_success: self.node_exit_success,
            application_reaped: self.application_reaped,
            resources_joined: self.resources_joined,
            forced: self.forced,
        };
        receipt.validate()?;
        Ok(receipt)
    }
}

fn authority_environment(
    command: &mut Command,
    pod_uid: &str,
    resource_uid: &str,
    mut read: impl FnMut(&str) -> Result<String>,
) -> Result<()> {
    command
        .env("POD_UID", pod_uid)
        .env("KUBERIC_SET_UID", resource_uid);
    for name in ["KUBERNETES_SERVICE_HOST", "KUBERNETES_SERVICE_PORT"] {
        let value =
            read(name).with_context(|| format!("{name} is required for Node API access"))?;
        ensure!(
            !value.is_empty(),
            "{name} cannot be empty for Node API access"
        );
        command.env(name, value);
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairCrash {
    pub resource_uid: String,
    pub pod_uid: String,
    pub deployment: String,
    pub placement: kuberic_fm::Placement,
    pub host_pid: u32,
    pub application_pid: u32,
}

pub async fn run(path: &Path) -> Result<std::process::ExitCode> {
    // Install the handler before acquiring the child; tini forwards kubelet SIGTERM here.
    let mut term = signal(SignalKind::terminate())?;
    // ConfigMap keys are symlinks; the host deliberately accepts only regular files.
    let path = path
        .canonicalize()
        .context("resolving projected node configuration")?;
    let config = Config::read(&path).map_err(anyhow::Error::msg)?;
    let pod_uid = std::env::var("POD_UID").context("POD_UID is required")?;
    let resource_uid = std::env::var("KUBERIC_SET_UID").context("KUBERIC_SET_UID is required")?;
    ensure!(
        config
            .run_directory
            .file_name()
            .and_then(|name| name.to_str())
            == Some(&pod_uid),
        "configuration does not belong to this Pod UID"
    );
    let mut command = Command::new("/opt/kuberic/kuberic-node-host");
    command.arg("--config").arg(&path);
    let binding = config
        .authority
        .as_ref()
        .context("Node Pod has no Kubernetes authority binding")?;
    ensure!(
        binding.pod_uid == pod_uid && binding.cohort.allocation.resource_uid == resource_uid,
        "Node authority configuration changed original Pod or parent UID"
    );
    authority_environment(&mut command, &pod_uid, &resource_uid, |name| {
        Ok(std::env::var(name)?)
    })?;
    let mut owner = None;
    OwnedApp::start_inherited(&mut owner, command)?;
    let child = owner.as_mut().context("missing original node handle")?;
    let (exit, stopping) = supervise(child, &mut term, Duration::from_secs(23)).await?;
    let cleanup = child.cleanup_with_budget(Duration::from_secs(2))?;
    if !stopping && !exit.success() && binding.cohort.allocation.spec.disposable_pairs {
        let status: Value =
            serde_json::from_slice(&fs::read(config.run_directory.join("status.json"))?)?;
        ensure!(
            child.status().reaped
                && child.status().group_drained
                && status["deployment"] == config.deployment
                && status["node"] == serde_json::to_value(&config.node.identity)?
                && status["cleanup"]["clean"] != true,
            "unexpected pair exit lacks matching host evidence"
        );
        let crash = PairCrash {
            resource_uid,
            pod_uid,
            deployment: config.deployment,
            placement: config.node,
            host_pid: child.pid(),
            application_pid: status["application_pid"]
                .as_u64()
                .context("missing paired application PID")?
                .try_into()?,
        };
        let encoded = serde_json::to_vec(&crash)?;
        ensure!(
            encoded.len() < 4096,
            "pair crash report exceeds termination message budget"
        );
        fs::write("/dev/termination-log", encoded)?;
        return Ok(std::process::ExitCode::FAILURE);
    }
    ensure!(
        stopping,
        "node exited before controller-owned Pod deletion: {exit}"
    );
    let status: Value =
        serde_json::from_slice(&fs::read(config.run_directory.join("status.json"))?)?;
    let pid = status["application_pid"]
        .as_u64()
        .context("missing original application PID")?;
    let report = Report {
        resource_uid,
        deployment: config.deployment.clone(),
        pod_uid,
        node_id: config.node.identity.id.clone(),
        node_reaped: child.status().reaped && cleanup["reaped"] == true,
        node_exit_success: exit.success(),
        application_reaped: status["cleanup"]["application_cleaned"] == true
            && !Path::new("/proc").join(pid.to_string()).try_exists()?,
        resources_joined: child.status().group_drained
            && status["deployment"] == config.deployment
            && status["stage"] == "stopped"
            && status["cleanup"]["clean"] == true
            && status["cleanup"]["executor_closed"] == true
            && status["cleanup"]["store_closed"] == true
            && status["cleanup"]["channels_closed"] == true,
        forced: cleanup["forced"]
            .as_bool()
            .context("missing owned group cleanup result")?,
    };
    report.receipt().with_context(|| {
        format!("invalid physical cleanup report: {report:?}; runner={status}; owner={cleanup}")
    })?;
    let encoded = serde_json::to_vec(&report)?;
    ensure!(
        encoded.len() < 4096,
        "cleanup report exceeds termination-message limit"
    );
    fs::write("/dev/termination-log", encoded)?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn supervise(
    child: &mut OwnedApp,
    term: &mut Signal,
    budget: Duration,
) -> Result<(ExitStatus, bool)> {
    let mut stopping = false;
    let mut deadline = None;
    let exit = loop {
        if let Some(exit) = child.observed_exit()? {
            break exit;
        }
        ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "node exceeded graceful termination budget"
        );
        tokio::select! {
            received = term.recv(), if !stopping => {
                received.context("SIGTERM stream closed")?;
                deadline = Some(Instant::now() + budget);
                ensure!(
                    Command::new("/bin/kill")
                        .args(["-TERM", &child.pid().to_string()])
                        .status()?.success(),
                    "forwarding SIGTERM to original node failed"
                );
                stopping = true;
            }
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    };
    Ok((exit, stopping))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        os::{fd::AsRawFd, unix::process::ExitStatusExt},
        process::{Child, ChildStderr, Stdio},
        thread,
        time::Instant as WallClock,
    };

    fn marker(stderr: &mut ChildStderr, expected: &str) {
        let deadline = WallClock::now() + Duration::from_secs(5);
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 1024];
            match stderr.read(&mut chunk) {
                Ok(0) => panic!(
                    "helper closed before {expected}: {}",
                    String::from_utf8_lossy(&bytes)
                ),
                Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("helper diagnostics failed: {error}"),
            }
            if String::from_utf8_lossy(&bytes)
                .lines()
                .any(|line| line == expected)
            {
                return;
            }
            assert!(
                WallClock::now() < deadline,
                "missing {expected}: {}",
                String::from_utf8_lossy(&bytes)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    struct Helper(Child);

    impl Drop for Helper {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                self.0.kill().unwrap();
            }
            self.0.wait().unwrap();
        }
    }

    #[test]
    fn inherited_output_keeps_signal_and_deadline_supervision_responsive() {
        const MODE: &str = "KUBERIC_TEST_INHERITED_OUTPUT_HELPER";
        if let Ok(mode) = std::env::var(MODE) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut term = signal(SignalKind::terminate()).unwrap();
                    let mut command = if mode == "signal" {
                        Command::new("/usr/bin/yes")
                    } else {
                        let mut command = Command::new("/bin/sh");
                        command.args(["-c", "trap '' TERM; exec /usr/bin/yes blocked"]);
                        command
                    };
                    if mode == "signal" {
                        command.arg("blocked");
                    }
                    let mut owner = None;
                    OwnedApp::start_inherited(&mut owner, command).unwrap();
                    let child = owner.as_mut().unwrap();
                    assert!(child.logs().is_empty());
                    eprintln!("ready");
                    let result = supervise(child, &mut term, Duration::from_millis(200)).await;
                    if mode == "signal" {
                        let (exit, stopping) = result.unwrap();
                        assert!(stopping);
                        assert_eq!(exit.signal(), Some(15));
                    } else {
                        assert!(result
                            .unwrap_err()
                            .to_string()
                            .contains("graceful termination budget"));
                    }
                    let report = child.cleanup_with_budget(Duration::from_secs(3)).unwrap();
                    assert_eq!(report["forced"], mode == "deadline");
                    assert!(child.status().reaped && child.status().group_drained);
                    eprintln!("supervised");
                });
            return;
        }

        for mode in ["signal", "deadline"] {
            let (mut output, writer) = std::io::pipe().unwrap();
            let mut helper = Helper(Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "node::tests::inherited_output_keeps_signal_and_deadline_supervision_responsive",
                    "--nocapture", "--test-threads=1"])
                .env(MODE, mode)
                .stdin(Stdio::null())
                .stdout(writer.try_clone().unwrap())
                .stderr(Stdio::piped())
                .spawn().unwrap());
            let mut stderr = helper.0.stderr.take().unwrap();
            // Only the test's private pipe is made nonblocking, not shared stdio.
            unsafe {
                let flags = libc::fcntl(stderr.as_raw_fd(), libc::F_GETFL);
                assert!(flags >= 0);
                assert_eq!(
                    libc::fcntl(stderr.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                    0
                );
            }
            marker(&mut stderr, "ready");
            let deadline = WallClock::now() + Duration::from_secs(5);
            loop {
                let mut descriptor = libc::pollfd {
                    fd: writer.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
                assert!(ready >= 0);
                if ready == 0 {
                    break;
                }
                assert_eq!(descriptor.revents & libc::POLLERR, 0);
                assert!(
                    WallClock::now() < deadline,
                    "child output never reached backpressure"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert!(Command::new("/bin/kill")
                .args(["-TERM", &helper.0.id().to_string()])
                .status()
                .unwrap()
                .success());
            // The helper must finish supervising before the sink is drained.
            marker(&mut stderr, "supervised");
            drop(writer);
            let drain =
                thread::spawn(move || std::io::copy(&mut output, &mut std::io::sink()).unwrap());
            let deadline = WallClock::now() + Duration::from_secs(5);
            let exit = loop {
                if let Some(exit) = helper.0.try_wait().unwrap() {
                    break exit;
                }
                assert!(
                    WallClock::now() < deadline,
                    "supervisor helper did not exit"
                );
                thread::sleep(Duration::from_millis(5));
            };
            assert!(exit.success());
            drain.join().unwrap();
        }
    }

    #[test]
    fn owned_host_receives_only_explicit_identity_and_api_environment() {
        let mut command = Command::new("/usr/bin/env");
        authority_environment(&mut command, "original-pod", "original-set", |name| {
            Ok(match name {
                "KUBERNETES_SERVICE_HOST" => "127.0.0.1",
                "KUBERNETES_SERVICE_PORT" => "443",
                _ => panic!("unexpected inherited variable: {name}"),
            }
            .into())
        })
        .unwrap();
        let mut owner = None;
        OwnedApp::start(&mut owner, command).unwrap();
        let child = owner.as_mut().unwrap();
        child
            .wait_exit(std::time::Instant::now() + Duration::from_secs(3))
            .unwrap();
        child.cleanup_with_budget(Duration::from_secs(3)).unwrap();
        let actual: std::collections::BTreeSet<_> = child.logs().into_iter().collect();
        let expected = [
            "POD_UID=original-pod",
            "KUBERIC_SET_UID=original-set",
            "KUBERNETES_SERVICE_HOST=127.0.0.1",
            "KUBERNETES_SERVICE_PORT=443",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(actual, expected);

        let mut missing = Command::new("/usr/bin/env");
        assert!(
            authority_environment(&mut missing, "pod", "set", |_| anyhow::bail!("missing"))
                .unwrap_err()
                .to_string()
                .contains("required for Node API access")
        );
    }
}
