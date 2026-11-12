use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc,
    },
    thread,
};

use anyhow::{anyhow, Context, Result};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        record::{self, ConnectionExt as RecordExt},
        xproto,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt,
    x11_utils::TryParse,
};

use crate::input_abstraction::{x11_button_to_mouse, x11_keycode_to_evdev, PlatformInputEvent};

#[derive(Debug, Clone)]
pub struct X11CaptureConfig {
    pub stop: Arc<AtomicBool>,
}

/// Spawn a background thread that captures global keyboard events via X11 RECORD extension.
/// Returns a receiver that yields `PlatformInputEvent` batches.
pub fn spawn_x11_capture_thread(
    config: X11CaptureConfig,
) -> Result<mpsc::Receiver<Vec<PlatformInputEvent>>> {
    let (sender, receiver) = mpsc::channel();

    thread::spawn(move || {
        if let Err(error) = run_x11_capture(config, sender) {
            tracing::error!("X11 capture thread failed: {error:#}");
        }
    });

    Ok(receiver)
}

fn run_x11_capture(
    config: X11CaptureConfig,
    sender: Sender<Vec<PlatformInputEvent>>,
) -> Result<()> {
    // RECORD requires two connections: control and data
    let (ctrl_conn, _) =
        RustConnection::connect(None).context("failed to connect to X11 for RECORD control")?;
    let (data_conn, _) =
        RustConnection::connect(None).context("failed to connect to X11 for RECORD data")?;

    // Verify RECORD extension is available
    if ctrl_conn
        .extension_information(record::X11_EXTENSION_NAME)
        .context("failed to query RECORD extension info")?
        .is_none()
    {
        return Err(anyhow!("X11 RECORD extension is not available"));
    }

    let ver = ctrl_conn
        .record_query_version(
            record::X11_XML_VERSION.0 as _,
            record::X11_XML_VERSION.1 as _,
        )
        .context("failed to send RECORD query version")?
        .reply()
        .context("failed to read RECORD query version reply")?;
    tracing::info!(
        "XRecord version: {}.{}",
        ver.major_version,
        ver.minor_version
    );

    let rc = ctrl_conn
        .generate_id()
        .context("failed to generate X11 id for RECORD context")?;

    let empty = record::Range8 { first: 0, last: 0 };
    let empty_ext = record::ExtRange {
        major: empty,
        minor: record::Range16 { first: 0, last: 0 },
    };
    let range = record::Range {
        core_requests: empty,
        core_replies: empty,
        ext_requests: empty_ext,
        ext_replies: empty_ext,
        delivered_events: empty,
        // Key events (2..=3) plus button events (4..=5): a mouse click is a
        // word boundary (Caramba parity). The mouse itself is never replayed.
        device_events: record::Range8 {
            first: xproto::KEY_PRESS_EVENT,
            last: xproto::BUTTON_RELEASE_EVENT,
        },
        errors: empty,
        client_started: false,
        client_died: false,
    };

    ctrl_conn
        .record_create_context(rc, 0, &[record::CS::ALL_CLIENTS.into()], &[range])
        .context("failed to create RECORD context")?
        .check()
        .context("RECORD create context failed")?;

    tracing::info!("X11 RECORD context created, starting capture");

    // XRecord constants not in x11rb yet
    const START_OF_DATA: u8 = 4;
    const RECORD_FROM_SERVER: u8 = 0;

    for reply in data_conn.record_enable_context(rc)? {
        if config.stop.load(Ordering::Relaxed) {
            break;
        }
        let reply = reply.context("RECORD enable context reply error")?;
        if reply.client_swapped {
            tracing::warn!("Byte-swapped clients are unsupported by XRecord");
            continue;
        }
        if reply.category == RECORD_FROM_SERVER {
            let events = parse_record_data(&reply.data)?;
            if !events.is_empty() && sender.send(events).is_err() {
                break;
            }
        } else if reply.category == START_OF_DATA {
            tracing::info!("X11 RECORD capture started");
        } else {
            tracing::debug!("X11 RECORD unknown category: {}", reply.category);
        }
    }

    // Clean up: disable context
    let _ = ctrl_conn.record_disable_context(rc);
    let _ = ctrl_conn.sync();

    tracing::info!("X11 RECORD capture stopped");
    Ok(())
}

fn parse_record_data(data: &[u8]) -> Result<Vec<PlatformInputEvent>> {
    let mut events = Vec::new();
    let mut remaining = data;

    while !remaining.is_empty() && remaining.len() >= 32 {
        match remaining[0] {
            xproto::KEY_PRESS_EVENT => {
                let (event, rest) =
                    xproto::KeyPressEvent::try_parse(remaining).map_err(|e| anyhow!("{e:?}"))?;
                if let Some(key) = x11_keycode_to_evdev(event.detail) {
                    events.push(PlatformInputEvent::KeyPress { key });
                }
                remaining = rest;
            }
            xproto::KEY_RELEASE_EVENT => {
                let (event, rest) =
                    xproto::KeyReleaseEvent::try_parse(remaining).map_err(|e| anyhow!("{e:?}"))?;
                if let Some(key) = x11_keycode_to_evdev(event.detail) {
                    events.push(PlatformInputEvent::KeyRelease { key });
                }
                remaining = rest;
            }
            xproto::BUTTON_PRESS_EVENT => {
                let (event, rest) =
                    xproto::ButtonPressEvent::try_parse(remaining).map_err(|e| anyhow!("{e:?}"))?;
                if let Some(button) = x11_button_to_mouse(event.detail) {
                    events.push(PlatformInputEvent::MousePress { button });
                }
                remaining = rest;
            }
            xproto::BUTTON_RELEASE_EVENT => {
                let (event, rest) = xproto::ButtonReleaseEvent::try_parse(remaining)
                    .map_err(|e| anyhow!("{e:?}"))?;
                if let Some(button) = x11_button_to_mouse(event.detail) {
                    events.push(PlatformInputEvent::MouseRelease { button });
                }
                remaining = rest;
            }
            0 => {
                // X11 reply: length at bytes 4-7 (in 4-byte units), total = length * 4 + 32
                if remaining.len() < 8 {
                    break;
                }
                let (length, _) = u32::try_parse(&remaining[4..8]).map_err(|e| anyhow!("{e:?}"))?;
                let len = usize::try_from(length).unwrap_or(0) * 4 + 32;
                if len > remaining.len() {
                    break;
                }
                remaining = &remaining[len..];
            }
            _ => {
                // Error or other event: fixed 32 bytes
                if remaining.len() < 32 {
                    break;
                }
                remaining = &remaining[32..];
            }
        }
    }

    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_abstraction::MouseButton;
    use evdev::Key;

    /// Build a synthetic 32-byte X11 core input event (key or button).
    fn wire_event(response_type: u8, detail: u8) -> Vec<u8> {
        let mut data = vec![0u8; 32];
        data[0] = response_type;
        data[1] = detail;
        data
    }

    #[test]
    fn parse_record_data_maps_button_press_to_mouse_click() {
        let data = wire_event(xproto::BUTTON_PRESS_EVENT, 1); // left button
        assert_eq!(
            parse_record_data(&data).unwrap(),
            vec![PlatformInputEvent::MousePress {
                button: MouseButton::Left
            }]
        );
    }

    #[test]
    fn parse_record_data_maps_button_release() {
        let data = wire_event(xproto::BUTTON_RELEASE_EVENT, 3); // right button
        assert_eq!(
            parse_record_data(&data).unwrap(),
            vec![PlatformInputEvent::MouseRelease {
                button: MouseButton::Right
            }]
        );
    }

    #[test]
    fn parse_record_data_ignores_wheel_and_side_buttons() {
        // X11 reports the wheel and side buttons as button 4/5/8/9; they do
        // not move the caret and must not reset the word buffer.
        for detail in [4u8, 5, 8, 9] {
            let data = wire_event(xproto::BUTTON_PRESS_EVENT, detail);
            assert!(parse_record_data(&data).unwrap().is_empty());
        }
    }

    #[test]
    fn parse_record_data_still_maps_key_events() {
        let mut data = wire_event(xproto::KEY_PRESS_EVENT, 38); // X11 keycode for KEY_A
        data.extend(wire_event(xproto::KEY_RELEASE_EVENT, 38));
        assert_eq!(
            parse_record_data(&data).unwrap(),
            vec![
                PlatformInputEvent::KeyPress { key: Key::KEY_A },
                PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            ]
        );
    }

    #[test]
    fn parse_record_data_parses_mixed_stream_in_order() {
        let mut data = Vec::new();
        data.extend(wire_event(xproto::KEY_PRESS_EVENT, 38));
        data.extend(wire_event(xproto::BUTTON_PRESS_EVENT, 1));
        data.extend(wire_event(xproto::KEY_RELEASE_EVENT, 38));
        data.extend(wire_event(xproto::BUTTON_RELEASE_EVENT, 1));
        assert_eq!(
            parse_record_data(&data).unwrap(),
            vec![
                PlatformInputEvent::KeyPress { key: Key::KEY_A },
                PlatformInputEvent::MousePress {
                    button: MouseButton::Left
                },
                PlatformInputEvent::KeyRelease { key: Key::KEY_A },
                PlatformInputEvent::MouseRelease {
                    button: MouseButton::Left
                },
            ]
        );
    }
}
