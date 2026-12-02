use super::*;

fn request(stream: &mut UnixStream, command: Command) {
    serde_json::to_writer(
        &mut *stream,
        &Request {
            version: VERSION,
            compact: false,
            id: 1,
            revision: None,
            command,
        },
    )
    .unwrap();
    stream.write_all(b"\n").unwrap();
}
fn reply(stream: &mut UnixStream) -> Reply {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn scanning_plugins_does_not_occupy_the_control_loop() {
    let (tx, rx) = mpsc::sync_channel(32);
    let public = Arc::new(Published::new(0));
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (mut catalog_client, catalog_server) = UnixStream::pair().unwrap();
    let worker_tx = tx.clone();
    let worker_public = public.clone();
    let scan = std::thread::spawn(move || {
        serve_with_catalog(catalog_server, worker_tx, worker_public, |_| {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(Vec::<alixer_lv2::Plugin>::new())
        })
    });
    request(&mut catalog_client, Command::Plugins);
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        rx.try_recv().is_err(),
        "Plugin scan must not enter the control queue"
    );

    let (mut control_client, control_server) = UnixStream::pair().unwrap();
    let control = std::thread::spawn(move || serve(control_server, tx, public));
    request(&mut control_client, Command::Snapshot);
    let incoming = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(incoming.request.command, Command::Snapshot));
    incoming
        .reply
        .send((Reply {
            version: VERSION,
            id: 1,
            revision: 0,
            result: Ok(Payload::Accepted),
        }, 0))
        .unwrap();
    assert!(matches!(
        reply(&mut control_client).result,
        Ok(Payload::Accepted)
    ));
    release_tx.send(()).unwrap();
    assert!(matches!(
        reply(&mut catalog_client).result,
        Ok(Payload::Plugins(_))
    ));
    drop(control_client);
    drop(catalog_client);
    control.join().unwrap().unwrap();
    scan.join().unwrap().unwrap();
}

#[test]
fn subscription_releases_metering_when_the_client_disconnects() {
    let (tx, rx) = mpsc::sync_channel(32);
    let public = Arc::new(Published::new(0));
    assert!(!public.metering.enabled());
    let (mut client, server) = UnixStream::pair().unwrap();
    let worker_public = public.clone();
    let worker = std::thread::spawn(move || serve(server, tx, worker_public));
    request(&mut client, Command::Subscribe);
    let respond = || {
        let incoming = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        incoming.reply.send((Reply { version: VERSION, id: 1, revision: 0,
            result: Ok(Payload::Accepted) }, 0)).unwrap();
    };
    respond();
    assert!(matches!(reply(&mut client).result, Ok(Payload::Accepted)));
    assert!(public.metering.enabled());
    client.shutdown(std::net::Shutdown::Both).unwrap();
    drop(client);
    respond();
    assert!(worker.join().unwrap().is_err());
    assert!(!public.metering.enabled());
}
