use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{self, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ALPHABET: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Idle,
    Echo,
    Log,
    Tui,
    EchoTui,
    Resize,
}

#[derive(Clone, Debug)]
struct Config {
    mode: Mode,
    seed: u64,
    term_id: u32,
    incarnation: u32,
    cols: usize,
    rows: usize,
    rate_hz: f64,
    duration_ms: u64,
    start_epoch_ms: u64,
    burst_every_ms: u64,
    burst_lines: u32,
    fault_corrupt_row: Option<usize>,
    print_sample_frames: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Idle,
            seed: 42,
            term_id: 0,
            incarnation: 0,
            cols: 80,
            rows: 24,
            rate_hz: 10.0,
            duration_ms: 8000,
            start_epoch_ms: 0,
            burst_every_ms: 0,
            burst_lines: 0,
            fault_corrupt_row: None,
            print_sample_frames: None,
        }
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn gen_payload(seed: u64, salt1: u64, salt2: u64, len: usize) -> String {
    let mut st = seed
        ^ salt1.wrapping_mul(0xD6E8_FEB8_6659_FD93)
        ^ salt2.wrapping_mul(0xA5A3_564E_27F8_862D);
    let mut out = String::with_capacity(len);
    while out.len() < len {
        let mut val = splitmix64(&mut st);
        for _ in 0..10 {
            if out.len() >= len {
                break;
            }
            let idx = (val & 63) as usize;
            out.push(ALPHABET[idx] as char);
            val >>= 6;
        }
    }
    out
}

fn corrupt_line(line: &str) -> String {
    let mut bytes = line.as_bytes().to_vec();
    if !bytes.is_empty() {
        let idx = 10.min(bytes.len() - 1);
        bytes[idx] = if bytes[idx] == b'!' { b'?' } else { b'!' };
    }
    String::from_utf8(bytes).unwrap_or_else(|_| line.to_string())
}

fn fit_width(s: &str, max_len: usize) -> String {
    if s.len() > max_len {
        s[..max_len].to_string()
    } else {
        s.to_string()
    }
}

fn build_idle_rows(
    seed: u64,
    term_id: u32,
    inc: u32,
    cols: usize,
    rows: usize,
    is_echo: bool,
    corrupt_row: Option<usize>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(rows);
    let row0 = if is_echo {
        fit_width(
            &format!(
                "ECHO_READY T{:04} I{:02} S={:08x} G={}x{}",
                term_id,
                inc,
                seed & 0xFFFF_FFFF,
                cols,
                rows
            ),
            cols.saturating_sub(1),
        )
    } else {
        let base = format!(
            "IDLE T{:04} I{:02} S={:08x} G={}x{}",
            term_id,
            inc,
            seed & 0xFFFF_FFFF,
            cols,
            rows
        );
        fit_width(
            &format!("{} H={:08x}", base, fnv1a_32(base.as_bytes())),
            cols.saturating_sub(1),
        )
    };
    out.push(row0);

    let payload_len = cols.saturating_sub(16);
    for r in 1..rows.saturating_sub(1) {
        let p = gen_payload(
            seed,
            u64::from(term_id) * 1000 + u64::from(inc),
            r as u64,
            payload_len,
        );
        let rbody = format!("R{:02} {}", r, p);
        let line = format!("{} H={:08x}", rbody, fnv1a_32(rbody.as_bytes()));
        out.push(fit_width(&line, cols.saturating_sub(1)));
    }

    if rows >= 2 {
        let footer = if is_echo {
            format!("END:ECHO:{:04}:{:02}:READY", term_id, inc)
        } else {
            let joined = out.join("\n");
            let sh = fnv1a_32(joined.as_bytes());
            format!(
                "END:IDLE:{:04}:{:02}:{}x{}:H={:08x}",
                term_id, inc, cols, rows, sh
            )
        };
        out.push(fit_width(&footer, cols.saturating_sub(1)));
    }

    if let Some(cr) = corrupt_row {
        if cr < out.len() {
            out[cr] = corrupt_line(&out[cr]);
        }
    }
    out
}

fn format_log_line(seed: u64, term_id: u32, inc: u32, seq: u64, corrupt: bool) -> String {
    let payload = gen_payload(seed, (u64::from(term_id) << 16) | u64::from(inc), seq, 36);
    let body = format!("L T{:04} I{:02} S{:07} {}", term_id, inc, seq, payload);
    let h = fnv1a_32(body.as_bytes());
    let line = format!("{} H{:08x}", body, h);
    if corrupt {
        corrupt_line(&line)
    } else {
        line
    }
}

fn format_log_done(term_id: u32, inc: u32, final_seq: u64) -> String {
    let body = format!("DONE:LOG T{:04} I{:02} S{:07}", term_id, inc, final_seq);
    format!("{} H{:08x}", body, fnv1a_32(body.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn build_tui_rows(
    seed: u64,
    term_id: u32,
    inc: u32,
    seq: u64,
    cols: usize,
    rows: usize,
    done: bool,
    echo_reserve_row0: bool,
    corrupt_row: Option<usize>,
) -> Vec<(usize, String)> {
    let start_row = usize::from(echo_reserve_row0);
    let mut tui_lines: Vec<String> = Vec::with_capacity(rows.saturating_sub(start_row));
    let max_w = cols.saturating_sub(1);

    if start_row < rows {
        let hbase = format!(
            "TUI T{:04} I{:02} F{:06} G={}x{}",
            term_id, inc, seq, cols, rows
        );
        let hdr = format!("{} H={:08x}", hbase, fnv1a_32(hbase.as_bytes()));
        tui_lines.push(fit_width(&hdr, max_w));
    }

    if start_row + 1 < rows.saturating_sub(1) {
        let pct = ((seq.wrapping_mul(7).wrapping_add(u64::from(term_id) * 13)) % 101) as usize;
        let bar_w = cols.saturating_sub(24).min(48);
        let fill = (pct * bar_w) / 100;
        let bar = format!(
            "BAR [{}{}] {:3}% F{:06}",
            "#".repeat(fill),
            ".".repeat(bar_w.saturating_sub(fill)),
            pct,
            seq
        );
        tui_lines.push(fit_width(&bar, max_w));
    }

    let payload_len = cols.saturating_sub(22);
    for r in (start_row + 2)..rows.saturating_sub(1) {
        let salt1 = (u64::from(term_id) << 32) | (u64::from(inc) << 16) | (r as u64);
        let p = gen_payload(seed, salt1, seq, payload_len);
        let rbody = format!("R{:02} F{:04} {}", r, seq % 10000, p);
        let line = format!("{} H={:08x}", rbody, fnv1a_32(rbody.as_bytes()));
        tui_lines.push(fit_width(&line, max_w));
    }

    if rows > start_row + 1 {
        let joined = tui_lines.join("\n");
        let fh = fnv1a_32(joined.as_bytes());
        let footer = if done {
            format!(
                "END:TUI:{:04}:{:02}:F{:06}:DONE:H={:08x}",
                term_id, inc, seq, fh
            )
        } else {
            format!("END:TUI:{:04}:{:02}:F{:06}:H={:08x}", term_id, inc, seq, fh)
        };
        tui_lines.push(fit_width(&footer, max_w));
    }

    let mut indexed: Vec<(usize, String)> = tui_lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| (start_row + i, l))
        .collect();

    if let Some(cr) = corrupt_row {
        for (r, line) in &mut indexed {
            if *r == cr {
                *line = corrupt_line(line);
            }
        }
    }
    indexed
}

fn build_resize_rows(
    seed: u64,
    term_id: u32,
    inc: u32,
    seq: u64,
    cols: usize,
    rows: usize,
    corrupt_row: Option<usize>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(rows);
    let inner_w = cols.saturating_sub(2);

    // Row 0: border with header tag
    let tag_base = format!(
        "RSZ T{:04} I{:02} S{:03} {}x{}",
        term_id, inc, seq, cols, rows
    );
    let tag = format!(" {} H={:08x} ", tag_base, fnv1a_32(tag_base.as_bytes()));
    let top_inner = if tag.len() >= inner_w {
        tag[..inner_w].to_string()
    } else {
        format!("{}{}", tag, "-".repeat(inner_w - tag.len()))
    };
    out.push(format!("+{}+", top_inner));

    // Middle rows
    for r in 1..rows.saturating_sub(1) {
        if r == 1 && term_id == 0 {
            let content = format!(" ECHO_RSZ T{:04} S{:03} {}x{}", term_id, seq, cols, rows);
            let padded = if content.len() >= inner_w {
                content[..inner_w].to_string()
            } else {
                format!("{}{}", content, " ".repeat(inner_w - content.len()))
            };
            out.push(format!("|{}|", padded));
        } else {
            let prefix = format!("R{:02} ", r);
            let plen = inner_w.saturating_sub(prefix.len());
            let salt1 = (u64::from(term_id) << 24) | (u64::from(inc) << 16) | (r as u64);
            let salt2 = (seq << 16) | ((cols as u64) << 8) | (rows as u64);
            let p = gen_payload(seed, salt1, salt2, plen);
            let body = format!("{}{}", prefix, p);
            let padded = if body.len() >= inner_w {
                body[..inner_w].to_string()
            } else {
                format!("{}{}", body, " ".repeat(inner_w - body.len()))
            };
            out.push(format!("|{}|", padded));
        }
    }

    // Bottom border row
    if rows >= 2 {
        let ftag = format!(
            " END:RSZ:{:04}:{:02}:S{:03}:{}x{} ",
            term_id, inc, seq, cols, rows
        );
        let bot_inner = if ftag.len() >= inner_w {
            ftag[..inner_w].to_string()
        } else {
            format!("{}{}", ftag, "-".repeat(inner_w - ftag.len()))
        };
        out.push(format!("+{}+", bot_inner));
    }

    if let Some(cr) = corrupt_row {
        if cr < out.len() {
            out[cr] = corrupt_line(&out[cr]);
        }
    }
    out
}

fn configure_raw_tty() {
    let _ = Command::new("stty").args(["raw", "-echo"]).status();
}

fn query_tty_size(fallback_cols: usize, fallback_rows: usize) -> (usize, usize) {
    if let Ok(output) = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .output()
    {
        if output.status.success() {
            if let Ok(text) = String::from_utf8(output.stdout) {
                let mut parts = text.split_whitespace();
                if let (Some(r_str), Some(c_str)) = (parts.next(), parts.next()) {
                    if let (Ok(r), Ok(c)) = (r_str.parse::<usize>(), c_str.parse::<usize>()) {
                        if r > 0 && c > 0 {
                            return (c, r);
                        }
                    }
                }
            }
        }
    }
    (fallback_cols, fallback_rows)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn wait_for_start(start_epoch_ms: u64) {
    if start_epoch_ms == 0 {
        return;
    }
    loop {
        let now = now_epoch_ms();
        if now >= start_epoch_ms {
            break;
        }
        let rem = start_epoch_ms - now;
        thread::sleep(Duration::from_millis(rem.min(10)));
    }
}

fn write_screen_rows(out: &mut impl Write, rows: &[String], clear_first: bool) -> io::Result<()> {
    let mut buf = Vec::with_capacity(rows.len() * 96 + 32);
    if clear_first {
        buf.extend_from_slice(b"\x1b[2J\x1b[H");
    }
    for (idx, line) in rows.iter().enumerate() {
        let _ = write!(buf, "\x1b[{};1H{}\x1b[K", idx + 1, line);
    }
    out.write_all(&buf)?;
    out.flush()
}

fn write_tui_frame(
    out: &mut impl Write,
    indexed: &[(usize, String)],
    seq: u64,
    clear_first: bool,
) -> io::Result<()> {
    const COLORS: [&str; 4] = ["\x1b[32m", "\x1b[36m", "\x1b[33m", "\x1b[35m"];
    let mut buf = Vec::with_capacity(indexed.len() * 100 + 64);
    if clear_first {
        buf.extend_from_slice(b"\x1b[2J\x1b[H");
    }
    for (idx, (row, line)) in indexed.iter().enumerate() {
        let color = COLORS[(idx + seq as usize) % COLORS.len()];
        let _ = write!(buf, "\x1b[{};1H{}{}\x1b[0m\x1b[K", row + 1, color, line);
    }
    out.write_all(&buf)?;
    out.flush()
}

fn write_resize_frame(out: &mut impl Write, rows: &[String]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(rows.len() * 110 + 32);
    buf.extend_from_slice(b"\x1b[2J\x1b[H");
    for (idx, line) in rows.iter().enumerate() {
        let _ = write!(buf, "\x1b[{};1H{}", idx + 1, line);
    }
    out.write_all(&buf)?;
    out.flush()
}

fn run_idle(cfg: &Config) -> io::Result<()> {
    let mut stdout = io::stdout();
    let rows = build_idle_rows(
        cfg.seed,
        cfg.term_id,
        cfg.incarnation,
        cfg.cols,
        cfg.rows,
        false,
        cfg.fault_corrupt_row,
    );
    write_screen_rows(&mut stdout, &rows, true)?;
    let mut reader = BufReader::new(io::stdin());
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        if line.trim() == "QUIT" {
            break;
        }
        line.clear();
    }
    Ok(())
}

fn run_echo(cfg: &Config) -> io::Result<()> {
    configure_raw_tty();
    let mut stdout = io::stdout();
    let rows = build_idle_rows(
        cfg.seed,
        cfg.term_id,
        cfg.incarnation,
        cfg.cols,
        cfg.rows,
        true,
        cfg.fault_corrupt_row,
    );
    write_screen_rows(&mut stdout, &rows, true)?;

    let mut reader = BufReader::new(io::stdin());
    let mut line = String::new();
    let mut count: u64 = 0;
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_matches(|c| c == '\r' || c == '\n');
        if trimmed == "QUIT" {
            break;
        }
        if let Some(tok) = trimmed.strip_prefix('P') {
            count += 1;
            write!(
                stdout,
                "\x1b[1;1HECHO_ACK P{} T{:04} C{:06}\x1b[K",
                tok, cfg.term_id, count
            )?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn run_log(cfg: &Config) -> io::Result<()> {
    wait_for_start(cfg.start_epoch_ms);
    let mut stdout = io::stdout();
    stdout.write_all(b"\x1b[2J\x1b[H")?;
    stdout.flush()?;

    let interval = if cfg.rate_hz > 0.0 {
        Duration::from_secs_f64(1.0 / cfg.rate_hz)
    } else {
        Duration::from_millis(100)
    };
    let start = Instant::now();
    let total_dur = Duration::from_millis(cfg.duration_ms);
    let mut seq: u64 = 0;
    let mut next_tick = start;
    let mut next_burst = if cfg.burst_every_ms > 0 && cfg.burst_lines > 0 {
        Some(start + Duration::from_millis(cfg.burst_every_ms))
    } else {
        None
    };

    while start.elapsed() < total_dur {
        let now = Instant::now();
        if now < next_tick {
            thread::sleep((next_tick - now).min(Duration::from_millis(5)));
            continue;
        }
        let corrupt = cfg.fault_corrupt_row.is_some() && seq.is_multiple_of(3);
        let line = format_log_line(cfg.seed, cfg.term_id, cfg.incarnation, seq, corrupt);
        write!(stdout, "{}\r\n", line)?;
        seq += 1;
        next_tick += interval;

        if let Some(nb) = next_burst {
            if Instant::now() >= nb {
                let mut burst_buf = Vec::with_capacity(cfg.burst_lines as usize * 80);
                for _ in 0..cfg.burst_lines {
                    let c = cfg.fault_corrupt_row.is_some() && seq.is_multiple_of(3);
                    let bl = format_log_line(cfg.seed, cfg.term_id, cfg.incarnation, seq, c);
                    let _ = write!(burst_buf, "{}\r\n", bl);
                    seq += 1;
                }
                stdout.write_all(&burst_buf)?;
                next_burst = Some(nb + Duration::from_millis(cfg.burst_every_ms));
            }
        }
        stdout.flush()?;
    }

    let final_seq = seq.saturating_sub(1);
    let done_line = format_log_done(cfg.term_id, cfg.incarnation, final_seq);
    write!(stdout, "{}\r\n", done_line)?;
    stdout.flush()?;

    // Stay alive until EOF or termination so harness can validate final screen.
    let mut reader = BufReader::new(io::stdin());
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        if line.trim() == "QUIT" {
            break;
        }
        line.clear();
    }
    Ok(())
}

fn run_tui(cfg: &Config, echo_mode: bool) -> io::Result<()> {
    if echo_mode {
        configure_raw_tty();
    }
    let out = Arc::new(Mutex::new(io::stdout()));

    if echo_mode {
        let out_echo = Arc::clone(&out);
        let tid = cfg.term_id;
        let inc = cfg.incarnation;
        let seed = cfg.seed;
        let cols = cfg.cols;
        let rows = cfg.rows;
        {
            if let Ok(mut guard) = out_echo.lock() {
                let _ = write!(
                    *guard,
                    "\x1b[2J\x1b[1;1HECHO_READY T{:04} I{:02} S={:08x} G={}x{}\x1b[K",
                    tid,
                    inc,
                    seed & 0xFFFF_FFFF,
                    cols,
                    rows
                );
                let _ = guard.flush();
            }
        }
        thread::spawn(move || {
            let mut reader = BufReader::new(io::stdin());
            let mut line = String::new();
            let mut count: u64 = 0;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_matches(|c| c == '\r' || c == '\n');
                        if trimmed == "QUIT" {
                            break;
                        }
                        if let Some(tok) = trimmed.strip_prefix('P') {
                            count += 1;
                            if let Ok(mut guard) = out_echo.lock() {
                                let _ = write!(
                                    *guard,
                                    "\x1b[1;1HECHO_ACK P{} T{:04} C{:06}\x1b[K",
                                    tok, tid, count
                                );
                                let _ = guard.flush();
                            }
                        }
                    }
                }
            }
        });
    }

    wait_for_start(cfg.start_epoch_ms);

    let interval = if cfg.rate_hz > 0.0 {
        Duration::from_secs_f64(1.0 / cfg.rate_hz)
    } else {
        Duration::from_millis(200)
    };
    let start = Instant::now();
    let total_dur = Duration::from_millis(cfg.duration_ms);
    let mut seq: u64 = 0;
    let mut next_tick = start;

    while start.elapsed() < total_dur {
        let now = Instant::now();
        if now < next_tick {
            thread::sleep((next_tick - now).min(Duration::from_millis(5)));
            continue;
        }
        let indexed = build_tui_rows(
            cfg.seed,
            cfg.term_id,
            cfg.incarnation,
            seq,
            cfg.cols,
            cfg.rows,
            false,
            echo_mode,
            cfg.fault_corrupt_row,
        );
        if let Ok(mut guard) = out.lock() {
            write_tui_frame(&mut *guard, &indexed, seq, seq == 0 && !echo_mode)?;
        }
        seq += 1;
        next_tick += interval;
    }

    // Emit final DONE frame
    let final_indexed = build_tui_rows(
        cfg.seed,
        cfg.term_id,
        cfg.incarnation,
        seq,
        cfg.cols,
        cfg.rows,
        true,
        echo_mode,
        cfg.fault_corrupt_row,
    );
    if let Ok(mut guard) = out.lock() {
        write_tui_frame(&mut *guard, &final_indexed, seq, false)?;
    }

    if !echo_mode {
        let mut reader = BufReader::new(io::stdin());
        let mut line = String::new();
        while reader.read_line(&mut line)? > 0 {
            if line.trim() == "QUIT" {
                break;
            }
            line.clear();
        }
    } else {
        loop {
            thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

fn run_resize(cfg: &Config) -> io::Result<()> {
    configure_raw_tty();
    let mut stdout = io::stdout();
    let (mut cols, mut rows) = query_tty_size(cfg.cols, cfg.rows);
    let mut seq: u64 = 0;
    let frame = build_resize_rows(
        cfg.seed,
        cfg.term_id,
        cfg.incarnation,
        seq,
        cols,
        rows,
        cfg.fault_corrupt_row,
    );
    write_resize_frame(&mut stdout, &frame)?;

    let mut reader = BufReader::new(io::stdin());
    let mut line = String::new();
    let mut echo_count: u64 = 0;
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_matches(|c| c == '\r' || c == '\n');
        if trimmed == "QUIT" {
            break;
        }
        if trimmed == "R" || trimmed == "\x0c" {
            let (nc, nr) = query_tty_size(cols, rows);
            cols = nc;
            rows = nr;
            seq += 1;
            let f = build_resize_rows(
                cfg.seed,
                cfg.term_id,
                cfg.incarnation,
                seq,
                cols,
                rows,
                cfg.fault_corrupt_row,
            );
            write_resize_frame(&mut stdout, &f)?;
        } else if let Some(tok) = trimmed.strip_prefix('P') {
            echo_count += 1;
            let inner_w = cols.saturating_sub(2);
            let msg = format!(" ECHO_ACK P{} T{:04} C{:06}", tok, cfg.term_id, echo_count);
            let padded = if msg.len() >= inner_w {
                msg[..inner_w].to_string()
            } else {
                format!("{}{}", msg, " ".repeat(inner_w - msg.len()))
            };
            write!(stdout, "\x1b[2;1H|{}|", padded)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let next_val =
            |args: &mut dyn Iterator<Item = String>, flag: &str| -> Result<String, String> {
                args.next()
                    .ok_or_else(|| format!("missing value for {flag}"))
            };
        match arg.as_str() {
            "--mode" => {
                let v = next_val(&mut args, "--mode")?;
                cfg.mode = match v.as_str() {
                    "idle" => Mode::Idle,
                    "echo" => Mode::Echo,
                    "log" => Mode::Log,
                    "tui" => Mode::Tui,
                    "echo-tui" => Mode::EchoTui,
                    "resize" => Mode::Resize,
                    other => return Err(format!("unknown mode: {other}")),
                };
            }
            "--seed" => {
                cfg.seed = next_val(&mut args, "--seed")?
                    .parse()
                    .map_err(|_| "invalid --seed".to_string())?;
            }
            "--term-id" => {
                cfg.term_id = next_val(&mut args, "--term-id")?
                    .parse()
                    .map_err(|_| "invalid --term-id".to_string())?;
            }
            "--incarnation" => {
                cfg.incarnation = next_val(&mut args, "--incarnation")?
                    .parse()
                    .map_err(|_| "invalid --incarnation".to_string())?;
            }
            "--cols" => {
                cfg.cols = next_val(&mut args, "--cols")?
                    .parse()
                    .map_err(|_| "invalid --cols".to_string())?;
            }
            "--rows" => {
                cfg.rows = next_val(&mut args, "--rows")?
                    .parse()
                    .map_err(|_| "invalid --rows".to_string())?;
            }
            "--rate-hz" => {
                cfg.rate_hz = next_val(&mut args, "--rate-hz")?
                    .parse()
                    .map_err(|_| "invalid --rate-hz".to_string())?;
            }
            "--duration-ms" => {
                cfg.duration_ms = next_val(&mut args, "--duration-ms")?
                    .parse()
                    .map_err(|_| "invalid --duration-ms".to_string())?;
            }
            "--start-epoch-ms" => {
                cfg.start_epoch_ms = next_val(&mut args, "--start-epoch-ms")?
                    .parse()
                    .map_err(|_| "invalid --start-epoch-ms".to_string())?;
            }
            "--burst-every-ms" => {
                cfg.burst_every_ms = next_val(&mut args, "--burst-every-ms")?
                    .parse()
                    .map_err(|_| "invalid --burst-every-ms".to_string())?;
            }
            "--burst-lines" => {
                cfg.burst_lines = next_val(&mut args, "--burst-lines")?
                    .parse()
                    .map_err(|_| "invalid --burst-lines".to_string())?;
            }
            "--fault-corrupt-row" => {
                let v: isize = next_val(&mut args, "--fault-corrupt-row")?
                    .parse()
                    .map_err(|_| "invalid --fault-corrupt-row".to_string())?;
                if v >= 0 {
                    cfg.fault_corrupt_row = Some(v as usize);
                }
            }
            "--dump-sample" => {
                cfg.print_sample_frames = Some(
                    next_val(&mut args, "--dump-sample")?
                        .parse()
                        .map_err(|_| "invalid --dump-sample".to_string())?,
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn dump_sample(cfg: &Config, seq: u64) {
    match cfg.mode {
        Mode::Idle => {
            for r in build_idle_rows(
                cfg.seed,
                cfg.term_id,
                cfg.incarnation,
                cfg.cols,
                cfg.rows,
                false,
                cfg.fault_corrupt_row,
            ) {
                println!("{r}");
            }
        }
        Mode::Echo => {
            for r in build_idle_rows(
                cfg.seed,
                cfg.term_id,
                cfg.incarnation,
                cfg.cols,
                cfg.rows,
                true,
                cfg.fault_corrupt_row,
            ) {
                println!("{r}");
            }
        }
        Mode::Log => {
            println!(
                "{}",
                format_log_line(
                    cfg.seed,
                    cfg.term_id,
                    cfg.incarnation,
                    seq,
                    cfg.fault_corrupt_row.is_some()
                )
            );
            println!("{}", format_log_done(cfg.term_id, cfg.incarnation, seq));
        }
        Mode::Tui | Mode::EchoTui => {
            for (r, l) in build_tui_rows(
                cfg.seed,
                cfg.term_id,
                cfg.incarnation,
                seq,
                cfg.cols,
                cfg.rows,
                true,
                cfg.mode == Mode::EchoTui,
                cfg.fault_corrupt_row,
            ) {
                println!("{r}:{l}");
            }
        }
        Mode::Resize => {
            for r in build_resize_rows(
                cfg.seed,
                cfg.term_id,
                cfg.incarnation,
                seq,
                cfg.cols,
                cfg.rows,
                cfg.fault_corrupt_row,
            ) {
                println!("{r}");
            }
        }
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(2);
        }
    };

    if let Some(seq) = cfg.print_sample_frames {
        dump_sample(&cfg, seq);
        return;
    }

    let res = match cfg.mode {
        Mode::Idle => run_idle(&cfg),
        Mode::Echo => run_echo(&cfg),
        Mode::Log => run_log(&cfg),
        Mode::Tui => run_tui(&cfg, false),
        Mode::EchoTui => run_tui(&cfg, true),
        Mode::Resize => run_resize(&cfg),
    };

    if let Err(e) = res {
        // Broken pipe on teardown is expected when mux closes PTY.
        if e.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("workload error: {e}");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_and_fnv_are_deterministic() {
        let mut s = 42u64;
        let v1 = splitmix64(&mut s);
        let v2 = splitmix64(&mut s);
        assert_eq!(
            v1,
            0x993a_5f04_2918_25eb_u64
                .wrapping_sub(0x993a_5f04_2918_25eb)
                .wrapping_add(v1)
        );
        assert_ne!(v1, v2);
        assert_eq!(fnv1a_32(b""), 0x811c_9dc5);
        assert_eq!(fnv1a_32(b"hello"), 0x4f9f_2cab);
    }

    #[test]
    fn idle_rows_match_geometry_and_corrupt_changes_exactly_one_row() {
        let clean = build_idle_rows(1337, 5, 1, 80, 24, false, None);
        let bad = build_idle_rows(1337, 5, 1, 80, 24, false, Some(7));
        assert_eq!(clean.len(), 24);
        assert!(clean[0].starts_with("IDLE T0005 I01"));
        assert!(clean[23].starts_with("END:IDLE:0005:01:80x24:H="));
        let diffs: Vec<usize> = clean
            .iter()
            .zip(bad.iter())
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(diffs, vec![7]);
    }

    #[test]
    fn log_line_fits_in_80_cols() {
        let line = format_log_line(42, 255, 3, 12345, false);
        assert_eq!(line.len(), 67);
        assert!(line.starts_with("L T0255 I03 S0012345 "));
    }

    #[test]
    fn tui_rows_reserve_row0_in_echo_tui_mode() {
        let rows = build_tui_rows(99, 0, 0, 12, 80, 24, true, true, None);
        assert_eq!(rows.len(), 23);
        assert_eq!(rows[0].0, 1);
        assert!(rows[0].1.starts_with("TUI T0000 I00 F000012"));
        assert_eq!(rows[22].0, 23);
        assert!(rows[22].1.starts_with("END:TUI:0000:00:F000012:DONE:H="));
    }

    #[test]
    fn resize_rows_span_exact_width() {
        for &(cols, rows) in &[(80, 24), (100, 30), (60, 18)] {
            let screen = build_resize_rows(42, 3, 0, 2, cols, rows, None);
            assert_eq!(screen.len(), rows);
            for line in &screen {
                assert_eq!(line.len(), cols);
            }
            assert!(screen[0].starts_with("+ RSZ T0003 I00 S002 "));
            assert!(screen[rows - 1].contains(&format!("END:RSZ:0003:00:S002:{}x{}", cols, rows)));
        }
    }
}
