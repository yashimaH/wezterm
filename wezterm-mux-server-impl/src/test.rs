use crate::dispatch::process_async;
use crate::sessionhandler::{PduSender, SessionHandler};
use codec::Pdu;
use mux::{Mux, MuxNotification};
use promise::spawn::{spawn_into_main_thread, SimpleExecutor};
use smol::Async;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The mux is global, so the tests have to take turns
static MUX_LOCK: Mutex<()> = Mutex::new(());

fn set_new_mux() -> (MutexGuard<'static, ()>, Arc<Mux>) {
    let guard = MUX_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    // Don't touch the agent socket of the user running the tests
    config::use_this_configuration(config::Config {
        mux_enable_ssh_agent: false,
        ..config::Config::default_config()
    });
    let mux = Arc::new(Mux::new(None));
    Mux::set_mux(&mux);
    (guard, mux)
}

/// Returns the client and the server end of a connection
fn connect() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    (client, server)
}

#[test]
fn notifications_start_with_the_first_request() {
    let (_guard, mux) = set_new_mux();
    let (client, server) = connect();

    smol::block_on(async {
        let mut client = Async::new(client).unwrap();
        let server = process_async(Async::new(server).unwrap());
        let client = async move {
            // Runs after the server started to wait for a request
            mux.notify(MuxNotification::PaneFocused(1));

            Pdu::Ping(codec::Ping {})
                .encode_async(&mut client, 1)
                .await?;
            let reply = Pdu::decode_async(&mut client, None).await?;
            assert_eq!(reply.pdu, Pdu::Pong(codec::Pong {}));

            mux.notify(MuxNotification::PaneFocused(2));
            let notified = Pdu::decode_async(&mut client, None).await?;
            assert_eq!(
                notified.pdu,
                Pdu::PaneFocused(codec::PaneFocused { pane_id: 2 })
            );
            // Hanging up must end the session without an error
            drop(client);
            Ok(())
        };
        smol::future::try_zip(server, client).await.unwrap();
    });
}

/// Ends a session by closing the client while a reply is still unread, which
/// resets the connection
fn reset_connection(after_close: impl FnOnce(&Mux)) -> anyhow::Result<()> {
    let (_guard, mux) = set_new_mux();
    let (client, server) = connect();

    smol::block_on(async {
        let mut client = Async::new(client).unwrap();
        let server = process_async(Async::new(server).unwrap());
        let client = async move {
            Pdu::Ping(codec::Ping {})
                .encode_async(&mut client, 1)
                .await?;
            client.readable().await?;
            drop(client);
            after_close(&mux);
            Ok(())
        };
        smol::future::try_zip(server, client).await.map(|_| ())
    })
}

#[test]
fn reset_while_reading_is_a_normal_disconnect() {
    reset_connection(|_| {}).unwrap();
}

#[test]
fn reset_while_writing_is_a_normal_disconnect() {
    reset_connection(|mux| {
        for pane_id in 0..10 {
            mux.notify(MuxNotification::PaneFocused(pane_id));
        }
    })
    .unwrap();
}

/// Runs everything that is queued now and returns how many tasks that was
fn drain(executor: &SimpleExecutor) -> usize {
    let done = Arc::new(AtomicBool::new(false));
    spawn_into_main_thread({
        let done = Arc::clone(&done);
        async move { done.store(true, Ordering::SeqCst) }
    })
    .detach();
    let mut count = 0;
    loop {
        executor.tick().unwrap();
        if done.load(Ordering::SeqCst) {
            return count;
        }
        count += 1;
    }
}

#[test]
fn waiting_push_covers_later_requests() {
    let (_guard, _mux) = set_new_mux();
    let executor = SimpleExecutor::new();
    let mut handler = SessionHandler::new(PduSender::new(|_| Ok(())));

    for _ in 0..100 {
        handler.schedule_pane_push(1);
        handler.schedule_pane_push(2);
    }
    assert_eq!(drain(&executor), 2, "one push for each pane");

    // A push that has run must not swallow the output that follows it
    handler.schedule_pane_push(1);
    assert_eq!(drain(&executor), 1);
}
