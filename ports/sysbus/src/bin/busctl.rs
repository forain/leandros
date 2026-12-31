//! Minimal `busctl` for LeandrOS: only `busctl [--user|--system] [-q] call DEST PATH IFACE METHOD [SIG ARGS...]`,
//! the form COSMIC's system_actions uses. SIG may combine s, o, i, u, x, t, b, d, y, n, q.
//!
//! The reply is printed on one line as systemd's busctl prints it: the signature of the body, then the values
//! (`s "text"`, `as 2 "a" "b"`, `a{sv} 1 "key" u 5`; a variant is its signature and its value). Nothing for an empty
//! reply or with `-q`.
use std::fmt::Write;
use zbus::zvariant::{ObjectPath, Structure, StructureBuilder, Value};
use zbus::Connection;

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

fn parse_arg(c: char, s: &str) -> Result<Value<'static>, String> {
    fn bad<E>(c: char, s: &str) -> impl Fn(E) -> String + '_ { move |_| format!("Failed to parse '{s}' as '{c}'") }
    Ok(match c {
        's' => Value::from(s.to_string()),
        'o' => Value::from(ObjectPath::try_from(s.to_string()).map_err(|e| e.to_string())?),
        'b' => Value::from(match s {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => return Err(format!("Failed to parse '{s}' as 'b'")),
        }),
        'y' => Value::from(s.parse::<u8>().map_err(bad(c, s))?),
        'n' => Value::from(s.parse::<i16>().map_err(bad(c, s))?),
        'q' => Value::from(s.parse::<u16>().map_err(bad(c, s))?),
        'i' => Value::from(s.parse::<i32>().map_err(bad(c, s))?),
        'u' => Value::from(s.parse::<u32>().map_err(bad(c, s))?),
        'x' => Value::from(s.parse::<i64>().map_err(bad(c, s))?),
        't' => Value::from(s.parse::<u64>().map_err(bad(c, s))?),
        'd' => Value::from(s.parse::<f64>().map_err(bad(c, s))?),
        _ => return Err(format!("Unsupported signature character '{c}'")),
    })
}

/// The signature of the body, as it is in the header of the message. zbus cannot tell one `(su)` argument from two
/// arguments `su` once it has parsed it.
fn body_signature(message: &[u8]) -> Option<&str> {
    let big = *message.first()? == b'B';
    let number = |at: usize| -> Option<usize> {
        let b: [u8; 4] = message.get(at..at + 4)?.try_into().ok()?;
        Some(if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) } as usize)
    };
    // Fixed header of 12 bytes, then the array of fields: each (code, variant), aligned to 8.
    let end = 16 + number(12)?;
    let mut at = 16;
    while at < end {
        let code = *message.get(at)?;
        let kind = *message.get(at + 2)?;
        let value = at + 2 + *message.get(at + 1)? as usize + 1;
        let next = match kind {
            b'g' => {
                let len = *message.get(value)? as usize;
                if code == 8 {
                    return std::str::from_utf8(message.get(value + 1..value + 1 + len)?).ok();
                }
                value + 1 + len + 1
            }
            b's' | b'o' => {
                let start = value.next_multiple_of(4);
                start + 4 + number(start)? + 1
            }
            b'u' => value.next_multiple_of(4) + 4,
            _ => return None,
        };
        at = next.next_multiple_of(8);
    }
    None
}

/// A string in quotes, escaped byte by byte as C does.
fn quoted(out: &mut String, s: &str) {
    out.push('"');
    for b in s.bytes() {
        match b {
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x0b => out.push_str("\\v"),
            b'\\' | b'"' | b'\'' => {
                out.push('\\');
                out.push(b as char);
            }
            0x20..=0x7e => out.push(b as char),
            _ => {
                let _ = write!(out, "\\{b:03o}");
            }
        }
    }
    out.push('"');
}

/// C's `%g`: six significant digits, without trailing zeros.
fn number_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-inf".into() } else { "inf".into() };
    }
    fn trim(s: &str) -> &str {
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.') } else { s }
    }
    let scientific = format!("{v:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if v != 0.0 && !(-4..6).contains(&exponent) {
        format!("{}e{}{:02}", trim(mantissa), if exponent < 0 { '-' } else { '+' }, exponent.abs())
    } else {
        trim(&format!("{v:.*}", (5 - exponent).max(0) as usize)).to_string()
    }
}

/// Append one value of a reply, each word after a space.
fn show(out: &mut String, v: &Value<'_>) {
    macro_rules! word {
        ($x:expr) => {{
            let _ = write!(out, " {}", $x);
        }};
    }
    match v {
        Value::U8(x) => word!(x),
        Value::Bool(x) => word!(x),
        Value::I16(x) => word!(x),
        Value::U16(x) => word!(x),
        Value::I32(x) => word!(x),
        Value::U32(x) => word!(x),
        Value::I64(x) => word!(x),
        Value::U64(x) => word!(x),
        Value::F64(x) => word!(number_g(*x)),
        Value::Str(x) => {
            out.push(' ');
            quoted(out, x);
        }
        Value::ObjectPath(x) => {
            out.push(' ');
            quoted(out, x);
        }
        Value::Signature(x) => {
            out.push(' ');
            quoted(out, &x.to_string());
        }
        Value::Value(x) => {
            word!(x.value_signature());
            show(out, x);
        }
        Value::Array(x) => {
            word!(x.len());
            x.iter().for_each(|e| show(out, e));
        }
        Value::Dict(x) => {
            word!(x.iter().count());
            for (key, value) in x.iter() {
                show(out, key);
                show(out, value);
            }
        }
        Value::Structure(x) => x.fields().iter().for_each(|f| show(out, f)),
        Value::Fd(x) => word!(std::os::fd::AsRawFd::as_raw_fd(x)),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut system = false;
    let mut quiet = false;
    let mut pos: Vec<String> = Vec::new();
    for a in std::env::args().skip(1) {
        if pos.is_empty() {
            match a.as_str() {
                "--user" => { system = false; continue; }
                "--system" => { system = true; continue; }
                "-q" | "--quiet" => { quiet = true; continue; }
                "--no-pager" | "--no-legend" | "--json=short" => continue,
                _ => {}
            }
        }
        pos.push(a);
    }
    if pos.first().map(String::as_str) != Some("call") || pos.len() < 5 {
        fail("Usage: busctl [--user|--system] [-q] call SERVICE OBJECT INTERFACE METHOD [SIGNATURE [ARGUMENT...]]");
    }
    let (dest, path, iface, method) = (&pos[1], &pos[2], &pos[3], &pos[4]);
    let sig = pos.get(5).map(String::as_str).unwrap_or("");
    let args = if pos.len() > 6 { &pos[6..] } else { &[][..] };
    if sig.chars().count() != args.len() {
        fail("Invalid number of arguments for signature.");
    }
    let conn = if system { Connection::system().await } else { Connection::session().await }
        .unwrap_or_else(|e| fail(&format!("Failed to connect to bus: {e}")));
    let reply = if sig.is_empty() {
        conn.call_method(Some(dest.as_str()), path.as_str(), Some(iface.as_str()), method.as_str(), &()).await
    } else {
        let mut b = StructureBuilder::new();
        for (c, s) in sig.chars().zip(args) {
            b = b.append_field(parse_arg(c, s).unwrap_or_else(|e| fail(&e)));
        }
        let body = b.build().unwrap_or_else(|e| fail(&e.to_string()));
        conn.call_method(Some(dest.as_str()), path.as_str(), Some(iface.as_str()), method.as_str(), &body).await
    };
    match reply {
        Ok(msg) => {
            if quiet {
                return;
            }
            let body = msg.body();
            if body.signature().to_string().is_empty() {
                return;
            }
            let fields = body.deserialize::<Structure>().unwrap_or_else(|e| fail(&format!("Failed to read the reply: {e}")));
            let mut out = body_signature(msg.data().bytes()).unwrap_or_default().to_string();
            fields.fields().iter().for_each(|f| show(&mut out, f));
            println!("{out}");
        }
        Err(e) => fail(&format!("Call failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn numbers_as_printf_g() {
        for (v, text) in [(0.0, "0"), (0.5, "0.5"), (100.0, "100"), (123456.0, "123456"), (1234567.0, "1.23457e+06"),
            (1e30, "1e+30"), (0.0001, "0.0001"), (0.00001, "1e-05"), (-2.5, "-2.5"), (999999.5, "1e+06")]
        {
            assert_eq!(super::number_g(v), text);
        }
    }
}
