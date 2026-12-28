//! A home battery as a service: a Resource Manager on a real WebSocket that measures,
//! obeys, falls back when the connection is gone, and comes back.
//!
//! ```console
//! $ cargo run --features tokio,testing --example battery_service            # with a manager in memory
//! $ cargo run --features tokio,testing --example battery_service -- ws://127.0.0.1:1234
//! ```
//!
//! The second form talks to `interop_cem`, or to any manager that speaks S2 JSON over a
//! bare WebSocket.
//!
//! The shape to take away is [`serve`]: one loop that waits for the session **and** for
//! the device at once. `Driver::step` can be dropped at any point, so nothing is lost when
//! the device speaks first.

use std::error::Error;
use std::time::Duration as StdDuration;

use s2_kit::io::{Driver, TextTransport, WebSocket};
use s2_kit::prelude::*;
use s2_kit::testing::{battery_details, battery_system};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role as WsRole;

/// The device. A real one would talk to an inverter.
struct Battery {
    state_of_charge: f64,
    /// Watts into the battery; negative while it discharges.
    power: f64,
}

impl Battery {
    /// What the battery does while no manager is in charge.
    fn fall_back(&mut self) {
        self.power = 0.0;
        println!("battery: idle until a manager is back");
    }

    fn measure(&mut self, elapsed: StdDuration) -> Vec<Message> {
        // 20 kWh, so a watt-second is this much of a percent.
        self.state_of_charge += self.power * elapsed.as_secs_f64() / (20_000.0 * 36.0);
        vec![
            frbc::StorageStatus::builder()
                .present_fill_level(self.state_of_charge)
                .build()
                .into(),
            PowerMeasurement::builder()
                .measurement_timestamp(Timestamp::now())
                .values(vec![PowerValue::new(
                    CommodityQuantity::ElectricPower3PhaseSymmetric,
                    self.power,
                )])
                .build()
                .into(),
        ]
    }
}

/// Run one connection to its end.
async fn serve<T: TextTransport>(
    transport: T,
    battery: &mut Battery,
    attempt: u32,
) -> (CloseReason, Option<Duration>) {
    // `scheduling` holds each instruction until its execution time.
    let config = RmConfig::default()
        .scheduling(32)
        .after_failed_attempts(attempt);
    let mut rm = RmSession::new(config, battery_details());
    let mut driver = Driver::new(transport);

    let period = StdDuration::from_millis(200);
    let mut readings = tokio::time::interval(period);
    let mut controlled = false;

    loop {
        tokio::select! {
            () = driver.step(&mut rm) => {}
            _ = readings.tick(), if controlled => {
                for message in battery.measure(period) {
                    if let Err(e) = rm.send(message, Timestamp::now()) {
                        eprintln!("not sent: {e}");
                    }
                }
            }
        }

        while let Some(event) = rm.poll_event() {
            match event {
                RmEvent::Ready { control_type } => {
                    println!("the manager activated {control_type:?}");
                    let now = Timestamp::now();
                    let mut system = battery_system(now);
                    system.message_id = Id::generate();
                    controlled = rm.send(system, now).is_ok();
                }
                RmEvent::Deselected => {
                    controlled = false;
                    battery.fall_back();
                }
                RmEvent::Due(instruction) => {
                    println!("due: {}", instruction.explanation);
                    battery.power = instruction.explanation.electric_power().unwrap_or(0.0);
                }
                RmEvent::Refused { report, .. } => eprintln!("refused: {report}"),
                RmEvent::Closed {
                    reason,
                    reconnect_after,
                    ..
                } => {
                    // Say goodbye if there is anything left to say.
                    driver.step(&mut rm).await;
                    battery.fall_back();
                    return (reason, reconnect_after);
                }
                _ => {}
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut battery = Battery {
        state_of_charge: 52.0,
        power: 0.0,
    };

    let Some(url) = std::env::args().nth(1) else {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(manager(theirs));
        let socket = WebSocketStream::from_raw_socket(ours, WsRole::Client, None).await;
        let (reason, _) = serve(WebSocket::from_stream(socket), &mut battery, 0).await;
        println!("closed: {reason}; at {:.4} %", battery.state_of_charge);
        return Ok(());
    };

    let mut attempt = 0;
    loop {
        let wait = match WebSocket::connect(&url, None).await {
            Ok(socket) => {
                let (reason, wait) = serve(socket, &mut battery, attempt).await;
                println!("closed: {reason}");
                attempt = 0;
                // `None` is a session that ended for good.
                let Some(wait) = wait else { return Ok(()) };
                wait
            }
            Err(e) => {
                eprintln!("{e}");
                attempt += 1;
                Backoff::default().delay_with(attempt)
            }
        };
        println!("again in {wait}");
        tokio::time::sleep(wait.into()).await;
    }
}

/// A manager that charges at half power for a second and then ends the session.
async fn manager(stream: tokio::io::DuplexStream) {
    let socket = WebSocketStream::from_raw_socket(stream, WsRole::Server, None).await;
    let mut cem = CemSession::new(CemConfig::default());
    let mut readings = 0;
    Driver::new(WebSocket::from_stream(socket))
        .run(&mut cem, |event, cem| {
            let now = Timestamp::now();
            let sent = match event {
                CemEvent::ResourceDescribed(_) => {
                    cem.select_control_type(ControlType::FillRateBasedControl, now)
                }
                CemEvent::Description { .. } => {
                    let start = now.checked_add(Duration::from_millis(300)).unwrap_or(now);
                    cem.instruct(s2_kit::testing::charge("charge-now", 0.5, start), now)
                }
                CemEvent::Measurement(_) if readings < 6 => {
                    readings += 1;
                    return;
                }
                CemEvent::Measurement(_) => {
                    cem.request_session(SessionRequestType::Terminate, Some("done".into()), now)
                }
                _ => return,
            };
            if let Err(e) = sent {
                eprintln!("manager: {e}");
            }
        })
        .await;
}
