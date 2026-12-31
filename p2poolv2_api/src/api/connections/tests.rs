use super::*;
use axum::extract::ws::WebSocketUpgrade;
use axum::routing::{get, post};
use futures::{SinkExt, StreamExt};
use p2poolv2_lib::test_utils::TestLog;
use p2poolv2_lib::utils::tcp_listener::ACCEPT_ERROR_DELAY;
use std::future::pending;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::net::TcpStream;
use tokio::time::{advance, pause, resume, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, connect_async};

const MILLISECOND: Duration = Duration::from_millis(1);

#[test]
fn every_twenty_files_allow_one_connection() {
    assert_eq!(connection_limit(1_039), 51);
    assert_eq!(connection_limit(1_040), 52);
}

#[test]
fn files_beyond_those_a_node_asks_for_allow_no_more_connections() {
    assert_eq!(connection_limit(65_519), 3_275);
    assert_eq!(connection_limit(65_520), 3_276);
    assert_eq!(connection_limit(65_540), 3_276);
}

#[tokio::test]
async fn a_client_beyond_the_limit_is_served_when_a_connection_closes() {
    let listeners = TcpListenerSet::bind("127.0.0.1", 0, "Test server")
        .await
        .unwrap();
    let address = listeners.first_local_addr().unwrap();
    let (_stop_sender, stop_receiver) = watch::channel(false);
    let app = Router::new().route("/", get("answer"));
    tokio::spawn(serve(listeners, app, 2, stop_receiver));

    let first = TcpStream::connect(address).await.unwrap();
    let mut second = TcpStream::connect(address).await.unwrap();
    let mut third = TcpStream::connect(address).await.unwrap();

    //* The second is within the limit.
    let mut status = [0; 15];
    second.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    second.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");

    //* The third is one more, and waits for the first to close.
    third.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    timeout(MILLISECOND * 200, third.read_exact(&mut status))
        .await
        .unwrap_err();
    drop(first);
    third.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");
}

#[tokio::test]
async fn a_websocket_keeps_its_place_until_it_closes() {
    let listeners = TcpListenerSet::bind("127.0.0.1", 0, "Test server")
        .await
        .unwrap();
    let address = listeners.first_local_addr().unwrap();
    let (_stop_sender, stop_receiver) = watch::channel(false);
    let app = Router::new().route("/", get("answer")).route(
        "/ws",
        get(|upgrade: WebSocketUpgrade| async {
            upgrade.on_upgrade(|mut socket| async move {
                while let Some(Ok(_)) = socket.recv().await {}
            })
        }),
    );
    tokio::spawn(serve(listeners, app, 1, stop_receiver));

    let (socket, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let mut status = [0; 15];
    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    timeout(MILLISECOND * 200, client.read_exact(&mut status))
        .await
        .unwrap_err();

    drop(socket);
    client.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");
}

#[tokio::test]
async fn a_stopped_server_takes_no_connection() {
    let listeners = TcpListenerSet::bind("127.0.0.1", 0, "Test server")
        .await
        .unwrap();
    let address = listeners.first_local_addr().unwrap();
    let (stop_sender, stop_receiver) = watch::channel(false);
    let serving = tokio::spawn(serve(listeners, Router::new(), 1, stop_receiver));

    stop_sender.send(true).unwrap();
    serving.await.unwrap();

    let error = TcpStream::connect(address).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn failing_accepts_go_on_and_are_logged_once_a_minute() {
    let (_stop_sender, stop_receiver) = watch::channel(false);
    let (log, _guard) = TestLog::capture();
    let serving = serve(
        TcpListenerSet::refusing_accepts(),
        Router::new(),
        1,
        stop_receiver,
    );

    //* If the first one kept its place, no second accept would follow and fail.
    timeout(WARNING_INTERVAL + ACCEPT_ERROR_DELAY * 2, serving)
        .await
        .unwrap_err();

    assert_eq!(
        log.text().matches("API server accept failed").count(),
        2,
        "{}",
        log.text()
    );
}

#[tokio::test]
async fn a_full_port_says_so_once_a_minute() {
    let listeners = TcpListenerSet::bind("127.0.0.1", 0, "Test server")
        .await
        .unwrap();
    let address = listeners.first_local_addr().unwrap();
    let (_stop_sender, stop_receiver) = watch::channel(false);
    let (log, _guard) = TestLog::capture();
    let app = Router::new().route("/", get("answer"));
    tokio::spawn(serve(listeners, app, 1, stop_receiver));
    let mut answer = Vec::new();

    let mut first = TcpStream::connect(address).await.unwrap();
    first
        .write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    first.read_to_end(&mut answer).await.unwrap();
    assert_eq!(
        log.text().matches("API server has 1 connections").count(),
        1
    );

    //* Full again within the minute.
    let mut second = TcpStream::connect(address).await.unwrap();
    second
        .write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    second.read_to_end(&mut answer).await.unwrap();
    assert_eq!(
        log.text().matches("API server has 1 connections").count(),
        1
    );

    //* Full again after it.
    pause();
    advance(WARNING_INTERVAL).await;
    resume();
    let mut third = TcpStream::connect(address).await.unwrap();
    third
        .write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    third.read_to_end(&mut answer).await.unwrap();
    assert_eq!(
        log.text().matches("API server has 1 connections").count(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn a_port_that_stays_full_says_so_every_minute() {
    let (log, _guard) = TestLog::capture();
    let mut places = Places::new(1);
    let _taken = places.take().await.unwrap();

    timeout(WARNING_INTERVAL * 5 / 2, places.take())
        .await
        .unwrap_err();

    assert_eq!(
        log.text().matches("API server has 1 connections").count(),
        3,
        "{}",
        log.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_connection_closes_at_the_time_limit() {
    let started = Instant::now();
    let (_client, server) = duplex(1_024);

    serve_connection(server, Router::new(), pending()).await;

    assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn half_a_request_head_closes_the_connection_at_the_time_limit() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();

    serve_connection(server, Router::new(), pending()).await;

    assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn a_request_head_that_ends_just_before_the_time_limit_is_answered() {
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", get("answer"));
    tokio::spawn(serve_connection(server, app, pending()));
    let mut status = [0; 15];

    client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    sleep(REQUEST_TIMEOUT - MILLISECOND).await;
    client.write_all(b"\r\n").await.unwrap();

    client.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");
}

#[tokio::test(start_paused = true)]
async fn the_time_limit_starts_again_after_an_answer() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", get("answer"));
    let serving = tokio::spawn(serve_connection(server, app, pending()));

    sleep(REQUEST_TIMEOUT - MILLISECOND).await;
    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    serving.await.unwrap();

    assert_eq!(started.elapsed(), REQUEST_TIMEOUT * 2 - MILLISECOND);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_asks_every_thirty_seconds_keeps_its_connection() {
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", get("answer"));
    tokio::spawn(serve_connection(server, app, pending()));
    let mut answers = String::new();

    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    sleep(Duration::from_secs(30)).await;
    client
        .write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    client.read_to_string(&mut answers).await.unwrap();

    assert_eq!(answers.matches("HTTP/1.1 200 OK").count(), 2, "{answers}");
}

#[tokio::test(start_paused = true)]
async fn a_request_body_that_stands_still_is_refused_at_the_time_limit() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", post(|body: String| async { body }));
    tokio::spawn(serve_connection(server, app, pending()));
    let mut answer = String::new();

    client
        .write_all(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\na")
        .await
        .unwrap();
    client.read_to_string(&mut answer).await.unwrap();

    assert!(answer.starts_with("HTTP/1.1 400 Bad Request"), "{answer}");
    assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn a_slow_request_body_is_taken_while_it_keeps_coming() {
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", post(|body: String| async { body }));
    tokio::spawn(serve_connection(server, app, pending()));
    let mut answer = String::new();

    client
        .write_all(b"POST / HTTP/1.1\r\nConnection: close\r\nContent-Length: 3\r\n\r\na")
        .await
        .unwrap();
    sleep(REQUEST_TIMEOUT - MILLISECOND).await;
    client.write_all(b"b").await.unwrap();
    sleep(REQUEST_TIMEOUT - MILLISECOND).await;
    client.write_all(b"c").await.unwrap();
    client.read_to_string(&mut answer).await.unwrap();

    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(answer.ends_with("\r\n\r\nabc"), "{answer}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_takes_longer_than_the_time_limit_arrives() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route(
        "/",
        get(|| async {
            sleep(REQUEST_TIMEOUT * 10).await;
            "answer"
        }),
    );
    tokio::spawn(serve_connection(server, app, pending()));
    let mut answer = String::new();

    client
        .write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    client.read_to_string(&mut answer).await.unwrap();

    assert!(answer.ends_with("\r\n\r\nanswer"), "{answer}");
    assert_eq!(started.elapsed(), REQUEST_TIMEOUT * 10);
}

#[tokio::test(start_paused = true)]
async fn a_websocket_may_stay_silent_longer_than_the_time_limit() {
    let (client, server) = duplex(1_024);
    let app = Router::new().route(
        "/",
        get(|upgrade: WebSocketUpgrade| async {
            upgrade.on_upgrade(|mut socket| async move {
                let message = socket.recv().await.unwrap().unwrap();
                socket.send(message).await.unwrap();
            })
        }),
    );
    tokio::spawn(serve_connection(server, app, pending()));

    let (mut socket, _) = client_async("ws://node/", client).await.unwrap();
    sleep(REQUEST_TIMEOUT * 10).await;
    socket.send(Message::text("still here")).await.unwrap();

    let echo = socket.next().await.unwrap().unwrap();
    assert_eq!(echo, Message::text("still here"));
}

#[tokio::test(start_paused = true)]
async fn a_stop_closes_a_silent_connection_at_once() {
    let started = Instant::now();
    let (_client, server) = duplex(1_024);

    serve_connection(server, Router::new(), sleep(MILLISECOND)).await;

    assert_eq!(started.elapsed(), MILLISECOND);
}

#[tokio::test(start_paused = true)]
async fn a_stop_closes_a_connection_that_rests_after_an_answer_at_once() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route("/", get("answer"));
    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();

    serve_connection(server, app, sleep(MILLISECOND)).await;

    let mut status = [0; 15];
    client.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");
    assert_eq!(started.elapsed(), MILLISECOND);
}

#[tokio::test(start_paused = true)]
async fn a_stop_lets_the_answer_in_progress_finish_and_closes() {
    let started = Instant::now();
    let (mut client, server) = duplex(1_024);
    let app = Router::new().route(
        "/",
        get(|| async {
            sleep(MILLISECOND * 5).await;
            "answer"
        }),
    );
    tokio::spawn(serve_connection(server, app, sleep(MILLISECOND)));
    let mut answer = String::new();

    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    client.read_to_string(&mut answer).await.unwrap();

    assert!(answer.ends_with("\r\n\r\nanswer"), "{answer}");
    assert_eq!(started.elapsed(), MILLISECOND * 5);
}
