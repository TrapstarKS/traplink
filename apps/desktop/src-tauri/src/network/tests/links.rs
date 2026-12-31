//! Which connection stays, what a failed one says, and slow drives behind it.
use super::*;

fn trust(core: &Core, other: &Core, address: String) {
    let (_directory, _core, mut peer) = receiving_fixture();
    let public = &other.identity.as_ref().unwrap().public;
    peer.id = device_id(other);
    peer.address = address;
    peer.fingerprint = fingerprint(public);
    core.data.lock().unwrap().peers.push(TrustedPeer {
        peer,
        public_key: STANDARD.encode(public),
    });
}
fn device_id(core: &Core) -> String {
    core.data.lock().unwrap().device_id.clone()
}
async fn serve(core: &Arc<Core>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let core = core.clone();
    tokio::spawn(async move {
        while let Ok((stream, address)) = listener.accept().await {
            tokio::spawn(accept(core.clone(), stream, address));
        }
    });
    address
}

/// Two computers that trust and serve each other.
struct Pair {
    _directories: [tempfile::TempDir; 2],
    cores: [Arc<Core>; 2],
    ids: [String; 2],
    addresses: [SocketAddr; 2],
}
async fn pair() -> Pair {
    let directories = [0, 1].map(|_| tempfile::tempdir().unwrap());
    let cores = [0, 1].map(|n: usize| Core::for_test(directories[n].path().to_path_buf(), 48372));
    let addresses = [serve(&cores[0]).await, serve(&cores[1]).await];
    trust(&cores[0], &cores[1], addresses[1].to_string());
    trust(&cores[1], &cores[0], addresses[0].to_string());
    Pair {
        ids: [device_id(&cores[0]), device_id(&cores[1])],
        _directories: directories,
        cores,
        addresses,
    }
}
impl Pair {
    /// `from` reconnects to the other computer, through `address`.
    async fn dial(&self, from: usize, address: SocketAddr) -> Result<Peer, String> {
        let peer = Some(self.ids[1 - from].clone());
        connect(self.cores[from].clone(), address.to_string(), None, peer).await
    }
    fn link(&self, from: usize) -> Option<Uuid> {
        let link = session(&self.cores[from], &self.ids[1 - from]).ok()?;
        Some(link.generation)
    }
}

/// After an outage both computers redial, and one of them is slower, for
/// example because it tried an old address first.
#[tokio::test]
async fn a_late_reconnect_keeps_the_connection_in_use() {
    let pair = pair().await;
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_route = relay.local_addr().unwrap();
    let (arrives, arrived) = oneshot::channel();
    let destination = pair.addresses[0];
    tokio::spawn(async move {
        let (mut from, _) = relay.accept().await.unwrap();
        arrived.await.unwrap();
        let mut to = TcpStream::connect(destination).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
    });
    let quick = async {
        pair.dial(0, pair.addresses[1]).await.unwrap();
        settle(|| pair.link(1).is_some()).await;
        let links = [pair.link(0), pair.link(1)];
        arrives.send(()).unwrap();
        links
    };
    let (late, links) = tokio::join!(pair.dial(1, slow_route), quick);
    late.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!([pair.link(0), pair.link(1)], links);
}

#[tokio::test(flavor = "multi_thread")]
async fn dialling_each_other_at_once_leaves_a_connection() {
    let pair = pair().await;
    let (rounds, mut lost) = (30, 0);
    for _ in 0..rounds {
        let (one, two) = tokio::join!(
            pair.dial(0, pair.addresses[1]),
            pair.dial(1, pair.addresses[0])
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        let connected = pair.link(0).is_some() && pair.link(1).is_some();
        lost += usize::from(one.is_ok() && two.is_ok() && !connected);
        for from in [0, 1] {
            let _ = disconnect(&pair.cores[from], &pair.ids[1 - from]);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(lost, 0, "of {rounds} rounds ended without a connection");
}

/// A new invitation replaces the last one, and closing the dialog cancels it.
/// An address that does not answer, such as one of a VPN, must not hide that.
#[tokio::test]
async fn a_cancelled_invitation_says_so() {
    let directories = [0, 1].map(|_| tempfile::tempdir().unwrap());
    let [here, inviting] =
        [0, 1].map(|n: usize| Core::for_test(directories[n].path().to_path_buf(), 48372));
    let address = serve(&inviting).await.to_string();
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable = closed.local_addr().unwrap().to_string();
    drop(closed);
    inviting.listening.store(true, Ordering::Relaxed);
    for addresses in [vec![address.clone()], vec![address.clone(), unreachable]] {
        let invite = create_invite_for_addresses(&inviting, addresses).unwrap();
        // The person asks for another code, and then closes the dialog.
        create_invite_for_addresses(&inviting, vec![address.clone()]).unwrap();
        for _ in 0..2 {
            let result = connect_invitation(here.clone(), &invite.invitation).await;
            assert_eq!(result.err().as_deref(), Some(INVITE_OVER));
            cancel_invite(&inviting);
        }
    }
}

/// The receiver answers only once the whole file is on its drive.
#[tokio::test]
async fn a_file_that_is_slow_to_save_is_not_reported_as_failed() {
    let (directory, core, peer) = receiving_fixture();
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let path = directory.path().join("backup.bin");
    std::fs::write(&path, b"abc").unwrap();
    let send = tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { send_file(core, &id, &path).await }
    });
    loop {
        match remote.next().await.unwrap() {
            Wire::FileStart { request, .. } => {
                let error = None;
                remote.send(Wire::Ack { request, error }).await;
            }
            Wire::FileChunk { .. } => {}
            Wire::FileEnd { request } => {
                tokio::time::pause();
                tokio::time::sleep(Duration::from_secs(120)).await;
                tokio::time::resume();
                let error = None;
                remote.send(Wire::Ack { request, error }).await;
                break;
            }
            _ => panic!("unexpected message during the transfer"),
        }
    }
    let sent = send.await.unwrap();
    assert_eq!(sent.map(|transfer| transfer.status), Ok("complete".into()));
}

/// The only thread for file work is busy, as with a receive folder on a drive
/// that has to wake up.
fn with_a_sleeping_drive<F: std::future::Future<Output = ()>>(
    test: impl FnOnce(std::sync::mpsc::Sender<()>) -> F,
) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (awake, sleeping) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || sleeping.recv());
        test(awake).await;
    });
}
fn a_file(request: &str) -> Wire {
    Wire::FileStart {
        clipboard: None,
        share: None,
        request: request.into(),
        name: "report.txt".into(),
        bytes: 3,
    }
}

#[test]
fn a_receive_folder_that_wakes_up_does_not_stop_the_session() {
    with_a_sleeping_drive(|awake| async move {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        remote.send(a_file(&Uuid::new_v4().to_string())).await;
        remote.sync().await;
        awake.send(()).unwrap();
        let reply = remote.next().await;
        assert!(matches!(reply, Some(Wire::Ack { error: None, .. })));
        assert_eq!(
            remote.push(None, "report.txt", b"abc").await,
            None,
            "a second transfer next to the open one"
        );
    });
}

#[test]
fn a_transfer_given_up_while_the_drive_wakes_up_leaves_nothing_behind() {
    with_a_sleeping_drive(|awake| async move {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let request = Uuid::new_v4().to_string();
        remote.send(a_file(&request)).await;
        remote
            .send(Wire::FileAbort {
                request: request.clone(),
            })
            .await;
        remote.sync().await;
        awake.send(()).unwrap();
        settle(|| transfer_status(&core, &request).as_deref() == Some("failed")).await;
        remote.sync().await;
        let folder = receive_folder(&core).unwrap();
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
    });
}

/// Creating a file can have to wait for a drive too, after the folder was found.
/// The connection can be lost meanwhile.
#[test]
fn a_connection_lost_while_a_file_is_created_leaves_nothing_behind() {
    with_a_sleeping_drive(|folder| async move {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        remote.send(a_file(&Uuid::new_v4().to_string())).await;
        remote.sync().await;
        // The folder is next in line for the drive.
        tokio::time::sleep(Duration::from_millis(100)).await;
        // It is there at once, and the new file has to wait.
        let (awake, sleeping) = std::sync::mpsc::channel::<()>();
        let drive = tokio::task::spawn_blocking(move || sleeping.recv());
        folder.send(()).unwrap();
        let received = receive_folder(&core).unwrap();
        settle(|| received.exists()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(remote);
        settle(|| !is_connected(&core, &peer.id)).await;
        awake.send(()).unwrap();
        drive.await.unwrap().unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let left: Vec<_> = std::fs::read_dir(received).unwrap().flatten().collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    });
}

/// Virtual adapters have the same address on many computers, such as
/// 192.168.56.1 with VirtualBox. An invitation lists it as well, and at that
/// address this computer reaches itself.
#[tokio::test]
async fn an_address_that_both_computers_have_does_not_end_the_invitation() {
    let directories = [0, 1].map(|_| tempfile::tempdir().unwrap());
    let [mut here, inviting] =
        [0, 1].map(|n: usize| Core::for_test(directories[n].path().to_path_buf(), 48372));
    Arc::get_mut(&mut here).unwrap().local_ipv4 =
        crate::state::AddressCache::new(Arc::new(|| vec![Ipv4Addr::LOCALHOST]));
    let shared = serve(&here).await;
    here.data.lock().unwrap().settings.port = shared.port();
    // The firewall of the inviting computer turns this one away.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blocked = closed.local_addr().unwrap().to_string();
    drop(closed);
    inviting.listening.store(true, Ordering::Relaxed);
    let addresses = vec![shared.to_string(), blocked];
    let invite = create_invite_for_addresses(&inviting, addresses).unwrap();
    let error = connect_invitation(here, &invite.invitation).await.err();
    assert!(inviting.invite.lock().unwrap().is_some(), "still open");
    assert_ne!(error.as_deref(), Some(INVITE_OVER));
}

/// Older versions always keep the connection that was ready last.
#[tokio::test]
async fn a_crossed_dial_with_an_older_version_leaves_a_connection() {
    let (_directory, core, mut peer) = receiving_fixture();
    // This computer has the lower device ID.
    peer.id = format!("f{}", &peer.id[1..]);
    {
        let mut data = core.data.lock().unwrap();
        data.device_id = format!("0{}", &data.device_id[1..]);
        data.peers[0].peer.id = peer.id.clone();
    }
    let older = crate::link::CLIPBOARD_FOLLOWS - 1;
    // This computer's dial is ready first, on both computers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (dialled, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
    let (local, _) = noise_transport_pair();
    let stream = dialled.unwrap();
    install_session(core.clone(), stream, local, peer.clone(), older, true).unwrap();
    // Then the one of the older version, which closes the first for it.
    let mut second = connected_session(&core, &peer, older).await;
    drop(accepted.unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(is_connected(&core, &peer.id), "both connections are gone");
    second.sync().await;
}
