//! Probe a local file or HTTP range resource through the byte-source layer.
//!
//! Usage: `source_probe <file|http(s)-url> [offset] [length]`

use nova_source::redact::{redact_path, redact_url};
use nova_source::{ByteSource, FileSource, HttpConfig, HttpRangeSource, MAX_READ};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.len() > 3 {
        usage();
        std::process::exit(2);
    }

    let target = &args[0];
    let offset = match args.get(1) {
        Some(value) => match value.parse::<u64>() {
            Ok(value) => value,
            Err(_) => fail("offset must be a non-negative integer"),
        },
        None => 0,
    };
    let length = match args.get(2) {
        Some(value) => match value.parse::<usize>() {
            Ok(value) if value <= MAX_READ => value,
            Ok(_) => fail("length exceeds the 8 MiB read cap"),
            Err(_) => fail("length must be a non-negative integer"),
        },
        None => 64,
    };

    let is_http = target
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || target
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));

    let source: Arc<dyn ByteSource> = if is_http {
        let config = HttpConfig {
            timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            max_read: MAX_READ,
        };
        match HttpRangeSource::open_with_config(target.clone(), config) {
            Ok(source) => Arc::new(source),
            Err(error) => fail(&error.to_string()),
        }
    } else {
        match FileSource::open(target) {
            Ok(source) => Arc::new(source),
            Err(error) => fail(&error.to_string()),
        }
    };

    let label = if is_http {
        redact_url(target)
    } else {
        redact_path(Path::new(target)).to_owned()
    };
    match source.len() {
        Some(length) => println!("source: {label}\nlength: {length}"),
        None => println!("source: {label}\nlength: unknown"),
    }

    let mut buf = vec![0u8; length];
    match source.read_at(offset, &mut buf) {
        Ok(read) => {
            println!("read_at({offset}, {length}): {read}");
            if read > 0 {
                println!("preview: {}", hex(&buf[..read.min(32)]));
            }
        }
        Err(error) => fail(&error.to_string()),
    }
}

fn usage() {
    eprintln!("usage: source_probe <file|http(s)-url> [offset] [length]");
    eprintln!("  length defaults to 64 and is capped at 8 MiB");
}

fn fail(message: &str) -> ! {
    eprintln!("error: {message}");
    std::process::exit(1);
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x} ");
    }
    out.trim_end().to_owned()
}
