//! Wall-clock benchmarks of the `bulb` executable. The results only mean something on an idle
//! machine, so CI just checks that they run.

use std::hint::black_box;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdout, Command, Stdio};

use bulb_client::{BulbController, WsSimTransport};
use criterion::{criterion_group, criterion_main, Criterion};
use tokio::runtime::Runtime;

const BULB: &str = env!("CARGO_BIN_EXE_bulb");

struct Hub {
    process: Child,
    url: String,
    /// The hub would panic if it printed to a closed pipe.
    _stdout: BufReader<ChildStdout>,
}

impl Hub {
    fn start() -> Self {
        let mut process = Command::new(BULB)
            .args(["sim-server", "--host", "127.0.0.1", "--port", "0"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the hub");
        let mut stdout = BufReader::new(process.stdout.take().expect("hub stdout"));
        let url = stdout
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.split_once("WebSocket: ").map(|(_, url)| url.into()))
            .expect("the hub prints its WebSocket address");
        Self {
            process,
            url,
            _stdout: stdout,
        }
    }

    async fn connect(&self) -> WsSimTransport {
        WsSimTransport::connect(&self.url, None)
            .await
            .expect("connect to the hub")
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn startup(c: &mut Criterion) {
    c.bench_function("cli/status", |b| {
        b.iter(|| {
            let output = Command::new(BULB)
                .args(["--state-file", "none", "status"])
                .output()
                .expect("run bulb status");
            assert!(output.status.success());
        })
    });
}

/// One acknowledged command, while the hub also updates every other client.
fn hub_command(c: &mut Criterion) {
    let runtime = Runtime::new().expect("tokio runtime");
    for listeners in [0, 32] {
        let hub = Hub::start();
        let (controller, _listeners) = runtime.block_on(async {
            let mut others = Vec::new();
            for _ in 0..listeners {
                others.push(hub.connect().await);
            }
            let transport = Box::new(hub.connect().await);
            (BulbController::from_transport(transport), others)
        });
        let mut brightness = 0u8;
        c.bench_function(&format!("hub/command/{listeners}_listeners"), |b| {
            b.iter(|| {
                brightness = brightness.wrapping_add(1);
                let reply = runtime.block_on(
                    controller.send_command(&bulb_core::Command::SetBrightness { brightness }),
                );
                black_box(reply.expect("the hub acknowledges the command"));
            })
        });
    }
}

criterion_group!(benches, startup, hub_command);
criterion_main!(benches);
