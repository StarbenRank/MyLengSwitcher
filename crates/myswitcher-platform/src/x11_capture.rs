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

use crate::input_abstraction::{
    x11_button_to_mouse, x11_keycode_to_evdev, PlatformInputEvent, PressedButtons,
};
use crate::injection::InjectionSuppressor;

#[derive(Debug, Clone)]
pub struct X11CaptureConfig {
    pub stop: Arc<AtomicBool>,
    /// Shared with the X11 injector: events produced by our own XTest
    /// injection (or still in flight within its suppression window) are not
    /// user input and must not reach the token buffer or press counters.
    pub suppressor: InjectionSuppressor,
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
        // X5: MotionNotify (6) включён только ради MouseDragMotion при
        // зажатой кнопке — idle motion парсер отбрасывает.
        device_events: record::Range8 {
            first: xproto::KEY_PRESS_EVENT,
            last: xproto::MOTION_NOTIFY_EVENT,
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

    // X5/D25: зажатые кнопки между reply-батчами — для MouseDragMotion.
    let mut held_buttons = PressedButtons::new();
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
            // Битый reply пропускается внутри парсера (warn + skip);
            // ошибка одного reply не должна убивать поток захвата навсегда.
            let events = parse_record_data(&reply.data, &mut held_buttons, &config.suppressor);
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

/// Парсинг одного RECORD-батча. Битый рекорд НЕ является ошибкой: он
/// логируется предупреждением и пропускается (следующие 32 байта — граница
/// следующего рекорда у событий фиксированного размера), reply с нечитаемой
/// длиной обрывает только остаток этого батча. Поток захвата обязан
/// переживать произвольный мусор от сервера/клиентов.
///
/// `suppressor` отсекает собственные XTest-инъекции: событие, попавшее в
/// активное окно инъекции, не отдаётся наверх как пользовательский ввод
/// (иначе перенабор замены переобрабатывался бы как набор и давал ложные
/// срабатывания/петли). Внутренний трекер кнопок обновляется всегда —
/// отпускание не должно «потерять» нажатие из-за фильтра.
fn parse_record_data(
    data: &[u8],
    held_buttons: &mut PressedButtons,
    suppressor: &InjectionSuppressor,
) -> Vec<PlatformInputEvent> {
    let mut events = Vec::new();
    let mut remaining = data;

    while !remaining.is_empty() && remaining.len() >= 32 {
        match remaining[0] {
            xproto::KEY_PRESS_EVENT => {
                // response_type 2 — core-событие клавиатуры.
                match xproto::KeyPressEvent::try_parse(remaining) {
                    Ok((event, rest)) => {
                        if let Some(key) = x11_keycode_to_evdev(event.detail) {
                            if !suppressor.should_ignore_captured_event() {
                                events.push(PlatformInputEvent::KeyPress { key });
                            }
                        }
                        remaining = rest;
                    }
                    Err(error) => {
                        tracing::warn!("X11 RECORD: skipping malformed key-press record: {error:?}");
                        remaining = &remaining[32..];
                    }
                }
            }
            xproto::KEY_RELEASE_EVENT => {
                match xproto::KeyReleaseEvent::try_parse(remaining) {
                    Ok((event, rest)) => {
                        if let Some(key) = x11_keycode_to_evdev(event.detail) {
                            if !suppressor.should_ignore_captured_event() {
                                events.push(PlatformInputEvent::KeyRelease { key });
                            }
                        }
                        remaining = rest;
                    }
                    Err(error) => {
                        tracing::warn!("X11 RECORD: skipping malformed key-release record: {error:?}");
                        remaining = &remaining[32..];
                    }
                }
            }
            xproto::BUTTON_PRESS_EVENT => {
                match xproto::ButtonPressEvent::try_parse(remaining) {
                    Ok((event, rest)) => {
                        if let Some(button) = x11_button_to_mouse(event.detail) {
                            held_buttons.press(button);
                            if !suppressor.should_ignore_captured_event() {
                                events.push(PlatformInputEvent::MousePress { button });
                            }
                        }
                        remaining = rest;
                    }
                    Err(error) => {
                        tracing::warn!("X11 RECORD: skipping malformed button-press record: {error:?}");
                        remaining = &remaining[32..];
                    }
                }
            }
            xproto::BUTTON_RELEASE_EVENT => {
                match xproto::ButtonReleaseEvent::try_parse(remaining) {
                    Ok((event, rest)) => {
                        if let Some(button) = x11_button_to_mouse(event.detail) {
                            held_buttons.release(button);
                            if !suppressor.should_ignore_captured_event() {
                                events.push(PlatformInputEvent::MouseRelease { button });
                            }
                        }
                        remaining = rest;
                    }
                    Err(error) => {
                        tracing::warn!("X11 RECORD: skipping malformed button-release record: {error:?}");
                        remaining = &remaining[32..];
                    }
                }
            }
            xproto::MOTION_NOTIFY_EVENT => {
                // X5: motion значим только при зажатой кнопке (жест
                // выделения); idle motion не производится никогда.
                match xproto::MotionNotifyEvent::try_parse(remaining) {
                    Ok((_, rest)) => {
                        if let Some(button) = held_buttons.first() {
                            if !suppressor.should_ignore_captured_event() {
                                events.push(PlatformInputEvent::MouseDragMotion { button });
                            }
                        }
                        remaining = rest;
                    }
                    Err(error) => {
                        tracing::warn!("X11 RECORD: skipping malformed motion record: {error:?}");
                        remaining = &remaining[32..];
                    }
                }
            }
            0 => {
                // D23: response_type 0 = X11 Error — всегда фиксированные
                // 32 байта; поле length в байтах 4..8 к Error не относится
                // и не читается.
                remaining = &remaining[32..];
            }
            1 => {
                // D23: response_type 1 = X11 Reply — length-prefixed:
                // 32-байтный заголовок плюс length * 4 байт, где length —
                // u32 в байтах 4..8.
                // (Цикл гарантирует remaining.len() >= 32, а u32 читается
                // всегда — guard'ов на длину заголовка не нужно.)
                let length = u32::from_ne_bytes([
                    remaining[4],
                    remaining[5],
                    remaining[6],
                    remaining[7],
                ]);
                let len = usize::try_from(length)
                    .ok()
                    .and_then(|units| units.checked_mul(4))
                    .and_then(|payload| payload.checked_add(32));
                match len {
                    Some(len) if len <= remaining.len() => remaining = &remaining[len..],
                    Some(len) => {
                        // Битый/оборванный reply: остаток батча не
                        // рассинхронизируется угадыванием длины — он
                        // отбрасывается целиком.
                        tracing::warn!("X11 RECORD: skipping truncated reply record (declared {len} bytes, {} available)", remaining.len());
                        break;
                    }
                    None => {
                        tracing::warn!("X11 RECORD: skipping reply with absurd length {length}");
                        break;
                    }
                }
            }
            _ => {
                // Other event: fixed 32 bytes
                if remaining.len() < 32 {
                    break;
                }
                remaining = &remaining[32..];
            }
        }
    }

    events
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

    /// Parse with a fresh suppressor (no own injection in progress) — the
    /// plain capture behaviour the pre-existing tests rely on.
    fn parse(data: &[u8], held: &mut PressedButtons) -> Vec<PlatformInputEvent> {
        parse_record_data(data, held, &InjectionSuppressor::new())
    }

    #[test]
    fn parse_record_data_maps_button_press_to_mouse_click() {
        let data = wire_event(xproto::BUTTON_PRESS_EVENT, 1); // left button
        let mut held = PressedButtons::new();
        assert_eq!(
            parse(&data, &mut held),
            vec![PlatformInputEvent::MousePress {
                button: MouseButton::Left
            }]
        );
    }

    #[test]
    fn parse_record_data_maps_button_release() {
        let data = wire_event(xproto::BUTTON_RELEASE_EVENT, 3); // right button
        let mut held = PressedButtons::new();
        held.press(MouseButton::Right);
        assert_eq!(
            parse(&data, &mut held),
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
            let mut held = PressedButtons::new();
            assert!(parse(&data, &mut held).is_empty());
        }
    }

    #[test]
    fn parse_record_data_still_maps_key_events() {
        let mut data = wire_event(xproto::KEY_PRESS_EVENT, 38); // X11 keycode for KEY_A
        data.extend(wire_event(xproto::KEY_RELEASE_EVENT, 38));
        let mut held = PressedButtons::new();
        assert_eq!(
            parse(&data, &mut held),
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
        let mut held = PressedButtons::new();
        assert_eq!(
            parse(&data, &mut held),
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

    #[test]
    fn parse_record_data_maps_motion_while_button_held() {
        // X5: press + motion + release в одном потоке — три события;
        // зажатая кнопка переживает вызовы (батчи RECORD).
        let mut held = PressedButtons::new();
        let press = wire_event(xproto::BUTTON_PRESS_EVENT, 1);
        assert_eq!(
            parse(&press, &mut held),
            vec![PlatformInputEvent::MousePress {
                button: MouseButton::Left
            }]
        );

        let motion = wire_event(xproto::MOTION_NOTIFY_EVENT, 0);
        assert_eq!(
            parse(&motion, &mut held),
            vec![PlatformInputEvent::MouseDragMotion {
                button: MouseButton::Left
            }]
        );

        let release = wire_event(xproto::BUTTON_RELEASE_EVENT, 1);
        assert_eq!(
            parse(&release, &mut held),
            vec![PlatformInputEvent::MouseRelease {
                button: MouseButton::Left
            }]
        );

        // Idle motion после отпускания не производится.
        assert!(parse(&motion, &mut held).is_empty());
    }

    #[test]
    fn parse_record_data_skips_malformed_records_without_erroring() {
        // Битый ввод не должен убивать поток захвата: усечённый рекорд,
        // reply с абсурдной длиной и мусорный тип пропускаются, валидные
        // события после мусора по-прежнему разбираются.
        let mut held = PressedButtons::new();

        // Усечённый key-press (< 32 байт) — пропуск остатка батча.
        let truncated = &wire_event(xproto::KEY_PRESS_EVENT, 38)[..10];
        assert!(parse(truncated, &mut held).is_empty());

        // D23: reply (response_type 1) с длиной u32::MAX — остаток батча
        // отбрасывается целиком (валидная клавиша после него не разбирается).
        let mut garbage_reply = vec![0u8; 32];
        garbage_reply[0] = 1;
        garbage_reply[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());
        let mut reply_then_key = garbage_reply;
        reply_then_key.extend(wire_event(xproto::KEY_PRESS_EVENT, 38));
        assert!(parse(&reply_then_key, &mut held).is_empty());

        // Мусорный 32-байтный рекорд (неизвестный тип) + валидная клавиша:
        // мусор пропущен по фиксированной границе, клавиша разобрана.
        let mut data = wire_event(200, 0);
        data.extend(wire_event(xproto::KEY_PRESS_EVENT, 38));
        assert_eq!(
            parse(&data, &mut held),
            vec![PlatformInputEvent::KeyPress { key: Key::KEY_A }]
        );
    }

    #[test]
    fn x11_capture_reply_longer_than_32_parses() {
        // D23: Reply (response_type 1) — length-prefixed: 32-байтный заголовок
        // + length * 4 байт. Внутри payload спрятан байт-«key press», чтобы
        // отличить правильный пропуск 40 байт от ошибочного шага в 32.
        let mut data = vec![0u8; 32 + 8];
        data[0] = 1; // Reply
        data[4..8].copy_from_slice(&2u32.to_ne_bytes()); // length = 2 * 4 = 8
        data[32] = xproto::KEY_PRESS_EVENT;
        data[33] = 38;
        data.extend(wire_event(xproto::KEY_PRESS_EVENT, 38));
        let mut held = PressedButtons::new();
        assert_eq!(
            parse(&data, &mut held),
            vec![PlatformInputEvent::KeyPress { key: Key::KEY_A }]
        );
    }

    #[test]
    fn x11_capture_error_is_fixed_32() {
        // D23: Error (response_type 0) — всегда 32 байта; байты 4..8 не
        // являются длиной (здесь u32::MAX) и не должны влиять на шаг.
        let mut data = vec![0u8; 32];
        data[0] = 0; // Error
        data[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());
        data.extend(wire_event(xproto::KEY_PRESS_EVENT, 38));
        let mut held = PressedButtons::new();
        assert_eq!(
            parse(&data, &mut held),
            vec![PlatformInputEvent::KeyPress { key: Key::KEY_A }]
        );
    }

    #[test]
    fn parse_record_data_drops_own_injected_events_during_injection() {
        // XTest-инъекция подтверждается RECORD'ом как обычное device-событие:
        // пока наша инъекция активна, её press/release не должны попадать в
        // поток как пользовательский ввод (иначе перенабор замены
        // переобрабатывается и даёт ложные срабатывания/петли).
        let suppressor = InjectionSuppressor::new();
        let mut held = PressedButtons::new();
        let mut data = wire_event(xproto::KEY_PRESS_EVENT, 38);
        data.extend(wire_event(xproto::KEY_RELEASE_EVENT, 38));

        // Пользовательское событие до инъекции проходит.
        assert_eq!(
            parse_record_data(&data, &mut held, &suppressor),
            vec![
                PlatformInputEvent::KeyPress { key: Key::KEY_A },
                PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            ]
        );

        // Собственная инъекция: события отбрасываются.
        let guard = suppressor.begin_injection();
        assert!(parse_record_data(&data, &mut held, &suppressor).is_empty());
        drop(guard);

        // Окно подавления после инъекции: ещё отбрасываются.
        assert!(parse_record_data(&data, &mut held, &suppressor).is_empty());

        // После окна снова пользовательский ввод.
        std::thread::sleep(std::time::Duration::from_millis(110));
        assert_eq!(
            parse_record_data(&data, &mut held, &suppressor),
            vec![
                PlatformInputEvent::KeyPress { key: Key::KEY_A },
                PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            ]
        );
    }

    #[test]
    fn parse_record_data_keeps_held_buttons_consistent_for_dropped_events() {
        // Отброшенные собственные button-события всё равно обновляют
        // трекер зажатых кнопок: пара press+release не оставляет «вечно
        // зажатой» кнопку и не теряет отпускание.
        let suppressor = InjectionSuppressor::new();
        let mut held = PressedButtons::new();
        let _guard = suppressor.begin_injection();

        let mut data = wire_event(xproto::BUTTON_PRESS_EVENT, 1);
        data.extend(wire_event(xproto::BUTTON_RELEASE_EVENT, 1));
        assert!(parse_record_data(&data, &mut held, &suppressor).is_empty());
        assert!(held.first().is_none());
    }
}
