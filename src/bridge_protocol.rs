//! Line request / length-prefixed response framing between the mod and the
//! `navidrome-bridge` helper program.
//!
//! Request: one UTF-8 line, e.g. `TRACK 7yjGm8t1OVDxri4OwUNnsl`.
//! Response: header line `OK <len>` or `ERR <len>`, then exactly `<len>`
//! body bytes. Shared by the mod (`bridge.rs`) and the helper binary.

use std::io::{self, BufRead, Write};

#[allow(dead_code)] // Used by the bridge binary
pub fn write_response<W: Write>(out: &mut W, ok: bool, body: &[u8]) -> io::Result<()> {
    out.write_all(format!("{} {}\n", if ok { "OK" } else { "ERR" }, body.len()).as_bytes())?;
    out.write_all(body)?;
    out.flush()
}

pub fn read_response<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut header = String::new();
    let n = reader
        .read_line(&mut header)
        .map_err(|e| format!("Reading bridge response: {e}"))?;
    if n == 0 {
        return Err("Bridge closed the connection".into());
    }
    let mut parts = header.split_whitespace();
    let status = parts.next().ok_or("Empty bridge response header")?;
    let len: usize = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("Bad bridge response header: {header:?}"))?;
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .map_err(|e| format!("Reading bridge response body: {e}"))?;
    match status {
        "OK" => Ok(body),
        "ERR" => Err(String::from_utf8_lossy(&body).into_owned()),
        other => Err(format!("Unexpected bridge status {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trip_ok_and_err() {
        let mut out = Vec::new();
        write_response(&mut out, true, b"hello").unwrap();
        write_response(&mut out, false, b"boom").unwrap();
        let mut reader = std::io::BufReader::new(Cursor::new(out));
        assert_eq!(read_response(&mut reader).unwrap(), b"hello");
        assert_eq!(read_response(&mut reader).unwrap_err(), "boom");
    }

    #[test]
    fn empty_body_and_close() {
        let mut out = Vec::new();
        write_response(&mut out, true, b"").unwrap();
        let mut reader = std::io::BufReader::new(Cursor::new(out));
        assert!(read_response(&mut reader).unwrap().is_empty());
        assert!(read_response(&mut reader).is_err());
    }
}
