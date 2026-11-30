//! A pairing QR code, drawn with block characters.

use std::io::{IsTerminal as _, Write as _};

use qrcode::{QrCode, render::unicode::Dense1x2};

/// Prints `payload` as a QR code. `again` clears the terminal first, so a refresh replaces the last one.
pub fn show(payload: &str, again: bool) -> anyhow::Result<()> {
    let code = QrCode::new(payload.as_bytes())
        .map_err(|_| anyhow::anyhow!("couldn't render the QR code"))?;
    let image = code.render::<Dense1x2>().quiet_zone(true).build();
    clear_if_terminal(again);
    println!("Scan this with WhatsApp, under Linked devices, Link a device.\n\n{image}");
    let _ = std::io::stdout().flush();
    Ok(())
}

/// Prints an 8-character pairing code. `again` clears the terminal first.
pub fn show_code(code: &str, again: bool) {
    clear_if_terminal(again);
    println!(
        "On the phone, open WhatsApp, then Linked devices, Link a device, \
Link with phone number instead, and enter:\n\n{}",
        dashed(code)
    );
    let _ = std::io::stdout().flush();
}

fn dashed(code: &str) -> String {
    if code.len() == 8 {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_owned()
    }
}

fn clear_if_terminal(again: bool) {
    if again && std::io::stdout().is_terminal() {
        print!("\x1b[2J\x1b[H");
    }
}
