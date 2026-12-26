use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use rayon::prelude::*;
use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use wfm_oxide::{TimeAxis, WfmFile};

#[derive(Parser, Debug)]
#[command(name = "wfm-oxide")]
#[command(about = "Fast reader and converter for proprietary oscilloscope waveform files")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print model, firmware, enabled channels, and sample count for a waveform file.
    Info {
        /// Path to a .wfm or .isf capture.
        path: PathBuf,
        /// Print machine-readable JSON instead of the human-friendly summary.
        #[arg(long)]
        json: bool,
    },
    /// Convert one or more waveform files into CSV or NPY.
    Convert {
        /// Paths to one or more .wfm or .isf captures.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Output file. Required when converting a single capture; rejected when --out-dir is given.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Directory to write outputs into when converting multiple captures. Each input
        /// becomes <out-dir>/<stem>.<ext> with extension inferred from --format (or --output for single inputs).
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Extract only the named 1-based channel. Omit to extract every enabled channel.
        #[arg(short, long)]
        channel: Option<usize>,
        /// Skip the first N samples per channel before writing.
        #[arg(long)]
        start: Option<usize>,
        /// Write at most N samples per channel (applied after --start).
        #[arg(long)]
        length: Option<usize>,
        /// Override the output format. Defaults to the --output extension.
        #[arg(short, long)]
        format: Option<Format>,
        /// Suppress the leading time column. Time is included by default when the
        /// format exposes a time axis.
        #[arg(long)]
        no_time: bool,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum Format {
    Csv,
    Npy,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Info { path, json } => cmd_info(&path, json),
        Cmd::Convert { paths, output, out_dir, channel, start, length, format, no_time } => {
            cmd_convert(paths, output, out_dir, channel, start, length, format, no_time)
        }
    }
}

fn cmd_info(path: &Path, json: bool) -> Result<()> {
    let wfm = open_wfm(path)?;
    let channels = wfm.enabled_channels();
    let time = wfm.time_axis();
    let n_pts_first = channels
        .first()
        .and_then(|ch| wfm.channel_sample_count(*ch).ok())
        .unwrap_or(0);

    if json {
        #[derive(Serialize)]
        struct TimeAxisOut { x_origin: f64, x_increment: f64, sample_rate: f64 }
        #[derive(Serialize)]
        struct ChannelOut {
            channel: usize,
            samples: usize,
            vertical_scale: Option<f32>,
            vertical_offset: Option<f32>,
            inverted: Option<bool>,
            coupling: Option<&'static str>,
            probe_ratio: Option<f32>,
        }
        #[derive(Serialize)]
        struct InfoOut<'a> {
            file: String,
            model: &'a str,
            firmware: &'a str,
            enabled_channels: &'a [usize],
            time_axis: Option<TimeAxisOut>,
            channels: Vec<ChannelOut>,
        }

        let channels_out: Vec<ChannelOut> = channels.iter().map(|&ch| {
            let n = wfm.channel_sample_count(ch).unwrap_or(0);
            let meta = wfm.channel_metadata(ch);
            ChannelOut {
                channel: ch,
                samples: n,
                vertical_scale: meta.as_ref().map(|m| m.vertical_scale),
                vertical_offset: meta.as_ref().map(|m| m.vertical_offset),
                inverted: meta.as_ref().map(|m| m.inverted),
                coupling: meta.as_ref().and_then(|m| m.coupling),
                probe_ratio: meta.as_ref().and_then(|m| m.probe_ratio),
            }
        }).collect();
        let out = InfoOut {
            file: path.display().to_string(),
            model: &wfm.model_number,
            firmware: &wfm.firmware_version,
            enabled_channels: &channels,
            time_axis: time.map(|t| TimeAxisOut {
                x_origin: t.x_origin,
                x_increment: t.x_increment,
                sample_rate: t.sample_rate(),
            }),
            channels: channels_out,
        };
        let json_text = serde_json::to_string_pretty(&out)?;
        println!("{}", json_text);
        return Ok(());
    }

    println!("File:     {}", path.display());
    println!("Model:    {}", wfm.model_number);
    println!("Firmware: {}", wfm.firmware_version);
    println!("Channels: {} enabled ({})", channels.len(), format_channel_list(&channels));

    if let Some(t) = time {
        println!("Sample rate: {}", format_si(t.sample_rate(), "Sa/s"));
        println!("Sample step: {}", format_si(t.x_increment, "s"));
        if n_pts_first > 0 {
            println!("Capture:     {} ({} samples)", format_si(n_pts_first as f64 * t.x_increment, "s"), n_pts_first);
        }
        println!("Time origin: {}", format_si(t.x_origin, "s"));
    } else {
        println!("Time axis:   <not available for this format>");
    }

    for ch in &channels {
        let n = wfm.channel_sample_count(*ch).unwrap_or(0);
        match wfm.channel_metadata(*ch) {
            Some(m) => {
                let coupling = m.coupling.unwrap_or("?");
                let probe = m
                    .probe_ratio
                    .map(|r| format!("{}x", r))
                    .unwrap_or_else(|| "?".to_string());
                let inv = if m.inverted { ", inverted" } else { "" };
                println!(
                    "  CH{}: {} samples, {}/div, offset {}, coupling {}, probe {}{}",
                    ch,
                    n,
                    format_si(m.vertical_scale as f64, "V"),
                    format_si(m.vertical_offset as f64, "V"),
                    coupling,
                    probe,
                    inv,
                );
            }
            None => println!("  CH{}: {} samples", ch, n),
        }
    }
    Ok(())
}

fn format_si(value: f64, unit: &str) -> String {
    if value == 0.0 || !value.is_finite() {
        return format!("{} {}", value, unit);
    }
    let abs = value.abs();
    let (scale, prefix) = if abs >= 1e9       { (1e-9,  "G")
                          } else if abs >= 1e6  { (1e-6,  "M")
                          } else if abs >= 1e3  { (1e-3,  "k")
                          } else if abs >= 1.0  { (1.0,   "")
                          } else if abs >= 1e-3 { (1e3,   "m")
                          } else if abs >= 1e-6 { (1e6,   "µ")
                          } else if abs >= 1e-9 { (1e9,   "n")
                          } else                { (1e12,  "p") };
    format!("{:.4} {}{}", value * scale, prefix, unit)
}

#[allow(clippy::too_many_arguments)]
fn cmd_convert(
    paths: Vec<PathBuf>,
    output: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    channel: Option<usize>,
    start: Option<usize>,
    length: Option<usize>,
    format: Option<Format>,
    no_time: bool,
) -> Result<()> {
    if paths.len() > 1 && output.is_some() {
        bail!("--output is only valid with a single input; use --out-dir for batches");
    }
    if paths.len() == 1 && out_dir.is_none() && output.is_none() {
        bail!("missing --output (single input) or --out-dir (batch)");
    }
    if let Some(dir) = out_dir.as_ref() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }

    let multi = paths.len() > 1;
    let mut n_failed = 0usize;
    for path in &paths {
        let result = (|| -> Result<()> {
            let resolved_format = match format {
                Some(f) => f,
                None => match &output {
                    Some(o) => infer_format(o)?,
                    None => bail!("--format is required when batch-converting without an inferable extension"),
                },
            };
            let resolved_output = match (&output, &out_dir) {
                (Some(o), _) => o.clone(),
                (None, Some(dir)) => {
                    let stem = path.file_stem()
                        .ok_or_else(|| anyhow!("cannot derive stem from {}", path.display()))?;
                    dir.join(stem).with_extension(format_extension(resolved_format))
                }
                (None, None) => unreachable!("validated above"),
            };
            if let Some(parent) = resolved_output.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
            }
            convert_one(path, &resolved_output, channel, start, length, resolved_format, no_time)
        })();
        if let Err(e) = result {
            if !multi {
                return Err(e);
            }
            eprintln!("Error: {}: {:#}", path.display(), e);
            n_failed += 1;
        }
    }
    if n_failed > 0 {
        bail!("{} of {} file(s) failed", n_failed, paths.len());
    }
    Ok(())
}

fn format_extension(f: Format) -> &'static str {
    match f { Format::Csv => "csv", Format::Npy => "npy" }
}

fn convert_one(
    path: &Path,
    output: &Path,
    channel: Option<usize>,
    start: Option<usize>,
    length: Option<usize>,
    format: Format,
    no_time: bool,
) -> Result<()> {
    let wfm = open_wfm(path)?;
    let enabled = wfm.enabled_channels();
    if enabled.is_empty() {
        bail!("No enabled channels in {}", path.display());
    }

    let channels: Vec<usize> = match channel {
        Some(ch) => {
            if !enabled.contains(&ch) {
                bail!("Channel {} is not enabled in {} (enabled: {})", ch, path.display(), format_channel_list(&enabled));
            }
            vec![ch]
        }
        None => enabled,
    };

    let mut data: Vec<Vec<f32>> = Vec::with_capacity(channels.len());
    for ch in &channels {
        let v = wfm.extract_channel(*ch, start, length)
            .with_context(|| format!("extracting CH{}", ch))?;
        data.push(v);
    }

    let n_samples = data[0].len();
    if data.iter().any(|c| c.len() != n_samples) {
        bail!("Channel sample counts differ; this format mixes channel lengths and is not yet supported by `convert`.");
    }

    let time_axis = if no_time { None } else { wfm.time_axis() };
    let start_pt = start.unwrap_or(0);

    match format {
        Format::Csv => write_csv(output, &channels, &data, n_samples, time_axis, start_pt)?,
        Format::Npy => write_npy(output, &channels, &data, n_samples, time_axis, start_pt)?,
    }
    let time_note = if time_axis.is_some() { " + time" } else { "" };
    eprintln!(
        "Wrote {} samples × {} channel(s){} to {}",
        n_samples,
        channels.len(),
        time_note,
        output.display()
    );
    Ok(())
}

fn open_wfm(path: &Path) -> Result<WfmFile> {
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 path: {:?}", path))?;
    WfmFile::open(path_str).with_context(|| format!("opening {}", path.display()))
}

fn infer_format(output: &Path) -> Result<Format> {
    let ext = output
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("csv") => Ok(Format::Csv),
        Some("npy") => Ok(Format::Npy),
        Some(other) => Err(anyhow!(
            "cannot infer format from .{} — pass --format csv|npy",
            other
        )),
        None => Err(anyhow!(
            "no extension on {} — pass --format csv|npy",
            output.display()
        )),
    }
}

fn format_channel_list(channels: &[usize]) -> String {
    channels
        .iter()
        .map(|c| format!("CH{}", c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Rows formatted by one task. Memory use is bounded by one batch of tasks.
const ROWS_PER_TASK: usize = 16 * 1024;

/// Format `n_rows` rows in parallel and write them in order.
///
/// `format(state, rows, out)` appends the given rows to `out`; `init` creates
/// the scratch state a task needs.
fn write_rows<S: Send>(
    w: &mut impl Write,
    n_rows: usize,
    init: impl Fn() -> S + Sync,
    format: impl Fn(&mut S, Range<usize>, &mut Vec<u8>) + Sync,
) -> std::io::Result<()> {
    let tasks = if n_rows <= ROWS_PER_TASK { 1 } else { 4 * rayon::current_num_threads() };
    let mut buffers: Vec<(S, Vec<u8>)> = (0..tasks).map(|_| (init(), Vec::new())).collect();
    for batch in (0..n_rows).step_by(tasks * ROWS_PER_TASK) {
        let fill = |(k, (state, out)): (usize, &mut (S, Vec<u8>))| {
            let start = (batch + k * ROWS_PER_TASK).min(n_rows);
            let end = (start + ROWS_PER_TASK).min(n_rows);
            out.clear();
            format(state, start..end, out);
        };
        if tasks == 1 {
            buffers.iter_mut().enumerate().for_each(fill);
        } else {
            buffers.par_iter_mut().enumerate().for_each(fill);
        }
        for (_, out) in &buffers {
            w.write_all(out)?;
        }
    }
    Ok(())
}

/// Append `value` exactly as `{}` prints it: the shortest digits that read back
/// to the same number, never in exponent notation.
///
/// `zmij` finds the digits several times faster than `core::fmt`, but the two
/// differ when the exact value lies halfway between the two shortest
/// candidates. Below 2^32 a value with that few decimals always ends with at
/// least 12 zero bits, so those (1 in 4096) and larger values go through `{}`.
fn push_f64(value: f64, out: &mut Vec<u8>) {
    let halfway_possible = value.to_bits().trailing_zeros() >= 12;
    // The comparison is also false for NaN.
    let in_range = value.abs() < 4_294_967_296.0;
    if !in_range || halfway_possible {
        write!(out, "{}", value).expect("writing to a Vec cannot fail");
        return;
    }
    let mut buffer = zmij::Buffer::new();
    let text = buffer.format_finite(value);
    // In this range only small values have an exponent: `-d.ddde-N`.
    let Some((mantissa, exponent)) = text.split_once("e-") else {
        out.extend_from_slice(text.strip_suffix(".0").unwrap_or(text).as_bytes());
        return;
    };
    let exponent: usize = exponent.parse().expect("zmij writes a decimal exponent");
    let digits = match mantissa.strip_prefix('-') {
        Some(rest) => {
            out.push(b'-');
            rest
        }
        None => mantissa,
    };
    out.extend_from_slice(b"0.");
    out.resize(out.len() + exponent - 1, b'0');
    out.extend(digits.bytes().filter(|&b| b != b'.'));
}

/// Remembers the text of recent voltages. An ADC produces few distinct codes
/// (256 at 8 bits), so nearly every sample repeats a value already formatted.
struct VoltText {
    slots: Vec<VoltSlot>,
}

#[derive(Copy, Clone)]
struct VoltSlot {
    bits: u32,
    /// Text length; 0 marks an empty slot.
    len: u8,
    text: [u8; 27],
}

impl VoltText {
    const SLOT_BITS: u32 = 10;

    fn new() -> Self {
        let empty = VoltSlot { bits: 0, len: 0, text: [0; 27] };
        VoltText { slots: vec![empty; 1 << Self::SLOT_BITS] }
    }

    fn append(&mut self, volts: f32, out: &mut Vec<u8>) {
        let bits = volts.to_bits();
        let slot = &mut self.slots[(bits.wrapping_mul(0x9e37_79b1) >> (32 - Self::SLOT_BITS)) as usize];
        if slot.len != 0 && slot.bits == bits {
            out.extend_from_slice(&slot.text[..slot.len as usize]);
            return;
        }
        let start = out.len();
        write!(out, "{}", volts).expect("writing to a Vec cannot fail");
        let text = &out[start..];
        // Very small or very large values do not fit and are formatted each time.
        if text.len() <= slot.text.len() {
            slot.bits = bits;
            slot.len = text.len() as u8;
            slot.text[..text.len()].copy_from_slice(text);
        }
    }
}

fn write_csv(
    output: &Path,
    channels: &[usize],
    data: &[Vec<f32>],
    n_samples: usize,
    time_axis: Option<TimeAxis>,
    start_pt: usize,
) -> Result<()> {
    let file = File::create(output).with_context(|| format!("creating {}", output.display()))?;
    let mut w = BufWriter::new(file);

    let mut header_cols: Vec<String> = Vec::with_capacity(channels.len() + 1);
    if time_axis.is_some() {
        header_cols.push("time".to_string());
    }
    header_cols.extend(channels.iter().map(|c| format!("CH{}", c)));
    writeln!(w, "{}", header_cols.join(","))?;

    write_rows(&mut w, n_samples, VoltText::new, |volts, rows, out| {
        for i in rows {
            if let Some(t) = time_axis {
                push_f64(t.at(start_pt + i), out);
            }
            for (k, col) in data.iter().enumerate() {
                if k > 0 || time_axis.is_some() {
                    out.push(b',');
                }
                volts.append(col[i], out);
            }
            out.push(b'\n');
        }
    })?;
    w.flush()?;
    Ok(())
}

fn write_npy(
    output: &Path,
    channels: &[usize],
    data: &[Vec<f32>],
    n_samples: usize,
    time_axis: Option<TimeAxis>,
    start_pt: usize,
) -> Result<()> {
    let file = File::create(output).with_context(|| format!("creating {}", output.display()))?;
    let mut w = BufWriter::new(file);

    // dtype + shape:
    //   time on:   structured 1D record [('time','<f8'), ('CH1','<f4'), ...]
    //   time off, 1 channel:    plain '<f4', shape (n,)
    //   time off, k channels:   plain '<f4', shape (n, k)
    let (descr, shape) = match (time_axis.is_some(), channels.len()) {
        (true, _) => {
            let mut fields = Vec::with_capacity(channels.len() + 1);
            fields.push("('time', '<f8')".to_string());
            for c in channels {
                fields.push(format!("('CH{}', '<f4')", c));
            }
            (format!("[{}]", fields.join(", ")), format!("({},)", n_samples))
        }
        (false, 1) => ("'<f4'".to_string(), format!("({},)", n_samples)),
        (false, k) => ("'<f4'".to_string(), format!("({}, {})", n_samples, k)),
    };

    let header_dict = format!(
        "{{'descr': {}, 'fortran_order': False, 'shape': {}, }}",
        descr, shape
    );

    let prefix_len = 10 + header_dict.len() + 1;
    let pad_len = (64 - (prefix_len % 64)) % 64;
    let header_padded = format!("{}{}\n", header_dict, " ".repeat(pad_len));
    let header_bytes = header_padded.as_bytes();
    if header_bytes.len() > u16::MAX as usize {
        bail!("NPY header too long for v1.0 format");
    }

    w.write_all(b"\x93NUMPY")?;
    w.write_all(&[0x01, 0x00])?;
    w.write_all(&(header_bytes.len() as u16).to_le_bytes())?;
    w.write_all(header_bytes)?;

    // Each record is the optional f64 time followed by one f32 per channel.
    let time_bytes = if time_axis.is_some() { 8 } else { 0 };
    let record = time_bytes + 4 * data.len();
    write_rows(&mut w, n_samples, || (), |_, rows, out| {
        out.resize(rows.len() * record, 0);
        if let Some(t) = time_axis {
            for (i, rec) in rows.clone().zip(out.chunks_exact_mut(record)) {
                rec[..8].copy_from_slice(&t.at(start_pt + i).to_le_bytes());
            }
        }
        for (k, col) in data.iter().enumerate() {
            let at = time_bytes + 4 * k;
            for (v, rec) in col[rows.clone()].iter().zip(out.chunks_exact_mut(record)) {
                rec[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    })?;
    w.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64) -> impl Iterator<Item = u64> {
        let mut x = seed;
        std::iter::repeat_with(move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        })
    }

    #[test]
    fn f64_text_matches_display() {
        let special = [
            0.0, -0.0, 1.0, -1.0, 0.1, 100.0, 123456.75, 1e15, 1e16, 1.5e16, 1.7e17, 1e21, 1e22,
            5e-324, f64::MIN_POSITIVE, f64::MAX, f64::MIN, 1e-4, 1.25e-5, 1e-5, 9.5e-7, -4.0e-8,
            f64::INFINITY, f64::NEG_INFINITY, f64::NAN,
        ];
        let any = noise(1).take(200_000).map(f64::from_bits);
        let times = noise(2).take(200_000).map(|b| -1.2051e-3 + (b % 1_000_000_000) as f64 * 4.0e-8);
        // Few significant bits: where halfway cases live.
        let dyadic = noise(5).take(200_000).map(|b| (b >> 44) as f64 / (1u64 << (b % 40)) as f64);
        let mut out = Vec::new();
        for v in special.into_iter().chain(any).chain(times).chain(dyadic) {
            out.clear();
            push_f64(v, &mut out);
            assert_eq!(std::str::from_utf8(&out).unwrap(), format!("{v}"));
        }
    }

    #[test]
    fn volt_text_matches_display() {
        let mut volts = VoltText::new();
        let mut out = Vec::new();
        // Few distinct values hit the slots; raw bit patterns evict and overflow them.
        let codes = noise(3).take(50_000).map(|b| (b % 256) as f32 * 0.04 - 5.08);
        let any = noise(4).take(50_000).map(|b| f32::from_bits(b as u32));
        for v in codes.chain(any).chain([0.0, -0.0, f32::MAX, f32::MIN_POSITIVE, f32::NAN]) {
            for _ in 0..2 {
                out.clear();
                volts.append(v, &mut out);
                assert_eq!(std::str::from_utf8(&out).unwrap(), format!("{v}"));
            }
        }
    }

    #[test]
    fn rows_are_written_once_and_in_order() {
        for n in [0, 1, ROWS_PER_TASK, ROWS_PER_TASK + 1, 40 * ROWS_PER_TASK + 7] {
            let mut got = Vec::new();
            write_rows(&mut got, n, || (), |_, rows, out| {
                for i in rows {
                    out.extend_from_slice(&(i as u32).to_le_bytes());
                }
            })
            .unwrap();
            let want: Vec<u8> = (0..n as u32).flat_map(u32::to_le_bytes).collect();
            assert!(got == want, "{n} rows");
        }
    }
}
