use super::*;
use std::os::unix::fs::PermissionsExt;
use wire::Role;

pub(super) async fn links(
    local: &NodeInstance,
    remote: &NodeInstance,
    header: GenerationHeader,
    peer: bool,
) -> (Link, Link) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (outbound, inbound) = if peer {
        (Role::Peer, Role::Peer)
    } else {
        (Role::Node, Role::Fm)
    };
    let (client, server) = tokio::join!(
        wire::connect(listener.local_addr().unwrap(), outbound, wire::deadline()),
        async {
            wire::accept(
                listener.accept().await.unwrap().0,
                inbound,
                wire::deadline(),
            )
            .await
        },
    );
    let bind = if peer { Link::new_peer } else { Link::new };
    (
        bind(
            client.unwrap(),
            local.clone(),
            remote.clone(),
            header.clone(),
        )
        .unwrap(),
        bind(server.unwrap(), remote.clone(), local.clone(), header).unwrap(),
    )
}

#[tokio::test]
async fn startup_refusal_keeps_the_executor_store_and_every_link_for_cleanup() {
    enum Fault {
        Attach,
        Register,
        Launch,
    }
    for fault in [Fault::Attach, Fault::Register, Fault::Launch] {
        let root = tempfile::tempdir().unwrap();
        let mut config = config::tests::config();
        config.schema_version = Lifetime::DisposablePair as u32;
        config.run_directory = root.path().join("run");
        config.package = root.path().join("package");
        config.parameters = vec![
            ("TargetReplicaSetSize".into(), "3".into()),
            ("MinReplicaSetSize".into(), "2".into()),
        ];
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fube/crates/samples/hosting-local-app/pkg-stateful");
        fs::create_dir_all(config.package.join("LocalService/Code")).unwrap();
        for manifest in [
            "ApplicationManifest.xml",
            "LocalService/ServiceManifest.xml",
        ] {
            fs::copy(source.join(manifest), config.package.join(manifest)).unwrap();
        }
        let program = config.package.join("LocalService/Code/hosting-local-app");
        fs::write(&program, b"invalid executable").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let local = config.node.identity.native().unwrap();
        let header = config.generation().unwrap();
        let (fm, remote) = links(
            &local,
            &config.fm.identity.native().unwrap(),
            header.clone(),
            false,
        )
        .await;
        let mut remotes = vec![remote];
        let mut host = Host::new(config, None).unwrap();
        host.fm = Some(fm);
        for peer in &mut host.peers {
            let (link, remote) = links(
                &local,
                &peer.placement.identity.native().unwrap(),
                header.clone(),
                true,
            )
            .await;
            peer.link = Some(link);
            remotes.push(remote);
        }
        host.create_node(local).await.unwrap();
        match fault {
            Fault::Attach => host.fm.as_ref().unwrap().retire(),
            Fault::Register => host.peers[1].link.as_ref().unwrap().retire(),
            Fault::Launch => {}
        }
        let error = host.attach(NodeDescription::default()).unwrap_err();
        assert_eq!(host.unattached.is_some(), matches!(fault, Fault::Attach));
        assert_eq!(host.node.is_some(), !matches!(fault, Fault::Attach));
        if matches!(fault, Fault::Register) {
            assert!(matches!(host.peers[0].binding, Binding::Open(_)));
        }
        if matches!(fault, Fault::Launch) {
            assert!(host
                .peers
                .iter()
                .all(|p| matches!(p.binding, Binding::Open(_))));
        }
        host.fail(error);
        let outcome = host.shutdown().await;
        assert!(!outcome.clean && outcome.activation_acquired, "{outcome:?}");
        assert!(
            outcome.executor_closed && outcome.application_cleaned,
            "{outcome:?}"
        );
        assert!(
            outcome.store_closed && outcome.channels_closed,
            "{outcome:?}"
        );
        assert_eq!(
            fs::read_dir(host.config.run_directory.join("hosting"))
                .unwrap()
                .count(),
            0
        );
        for remote in remotes {
            remote.close().await.unwrap();
        }
    }
}
