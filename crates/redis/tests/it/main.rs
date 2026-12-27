//! The Redis check against a real server in Docker.

use std::time::Duration;

use sisa_healthz_core::{HealthRegistry, Probe};
use sisa_healthz_redis::{
    RedisCheck,
    redis::{Client, aio::ConnectionManager},
};
use sisa_healthz_testing::{Server, eventually};

async fn connect(server: &Server) -> ConnectionManager {
    let client =
        Client::open(format!("redis://127.0.0.1:{}", server.port())).expect("the URL is valid");

    eventually(async || client.get_connection_manager().await).await
}

fn registry(connection: ConnectionManager) -> HealthRegistry {
    HealthRegistry::builder()
        .check("redis", RedisCheck::new(connection))
        .timeout(Duration::from_secs(2))
        .build()
        .expect("the test builds a valid registry")
}

#[tokio::test]
async fn a_running_server_is_healthy() {
    let server = Server::redis().await;
    let health = registry(connect(&server).await);

    health.run().await;

    assert!(health.probe(Probe::Ready).passed());
}

#[tokio::test]
async fn a_stopped_server_fails_readiness() {
    let server = Server::redis().await;
    let health = registry(connect(&server).await);

    server.stop().await;
    health.run().await;

    assert!(!health.probe(Probe::Ready).passed());
}

#[derive(Clone)]
struct UnexpectedReply;

// Returns a sentinel instead of PONG without contacting a server.
impl redis::aio::ConnectionLike for UnexpectedReply {
    fn req_packed_command<'a>(
        &'a mut self,
        _: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        Box::pin(async { Ok(redis::Value::SimpleString("sentinel".into())) })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        _: &'a redis::Pipeline,
        _: usize,
        _: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        panic!("the check sends one command")
    }

    fn get_db(&self) -> i64 {
        0
    }
}

#[tokio::test]
async fn an_unexpected_reply_returns_a_fixed_description() {
    let health = HealthRegistry::builder()
        .check("redis", RedisCheck::new(UnexpectedReply))
        .build()
        .expect("valid registry");
    health.run().await;

    let readiness = health.probe(Probe::Ready);
    assert!(!readiness.passed());
    assert!(!readiness.to_text(true).contains("sentinel"));
    assert_eq!(
        health.report().checks()[0].description(),
        Some("unexpected PING reply")
    );
    assert!(!health.report().to_json().to_string().contains("sentinel"));
}
