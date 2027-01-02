use crate::dispatch::process_async;
use codec::Pdu;
use mux::{Mux, MuxNotification};
use smol::Async;
use std::net::{TcpListener, TcpStream};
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

#[test]
fn notifications_start_with_the_first_request() {
    let (_guard, mux) = set_new_mux();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();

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
