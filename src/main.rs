//! CUPS filter and standalone CLI for AirPrint US Letter shipping-label auto-cropping.
//!
//! CUPS filter contract:
//!   `label-crop job-id user title copies options [file]`
//!   - 5 args: read input job from stdin; 6 args: read from `argv[5]`.
//!   - Write cropped 4"x6" PDF to stdout; emit CUPS log lines (`INFO:` / `ERROR:`) to stderr.
//!
//! Standalone CLI:
//!   `label-crop --input <path|-> --output <path|-> [--margin <pt>] [--dpi <dpi>]`

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::ops::RangeInclusive;
use std::path::Path;
use std::process::ExitCode;

use label_crop::pdf::{CropConfig, MAX_INPUT_BYTES, process_bytes};

const DEFAULT_CONF_PATH: &str = "/etc/label-crop/label-crop.conf";

enum Mode {
    CupsFilter {
        job_id: String,
        input_path: Option<String>,
        config: CropConfig,
    },
    Cli {
        input: String,
        output: String,
        config: CropConfig,
    },
}

fn apply_kv(cfg: &mut CropConfig, key: &str, val: &str) {
    match key {
        "PADDING_PT" | "LABEL_CROP_MARGIN_PT" => {
            if let Ok(parsed) = val.parse::<f64>()
                && parsed.is_finite()
                && (0.0..=36.0).contains(&parsed)
            {
                cfg.margin_pt = parsed;
            }
        }
        "DETECT_DPI" | "LABEL_CROP_DETECT_DPI" => {
            if let Ok(parsed) = val.parse::<u32>()
                && (50..=300).contains(&parsed)
            {
                cfg.detect_dpi = parsed;
            }
        }
        _ => {}
    }
}

fn load_config(conf_path: &Path) -> CropConfig {
    let mut cfg = CropConfig::default();
    if let Ok(text) = fs::read_to_string(conf_path) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                apply_kv(&mut cfg, k.trim(), v.trim());
            }
        }
    }
    for key in [
        "PADDING_PT",
        "LABEL_CROP_MARGIN_PT",
        "DETECT_DPI",
        "LABEL_CROP_DETECT_DPI",
    ] {
        if let Ok(val) = env::var(key) {
            apply_kv(&mut cfg, key, &val);
        }
    }
    cfg
}

/// Parse CUPS `page-ranges` syntax (e.g. `1`, `2-4`, `1,3-5`, `2-`, `-3`).
fn parse_page_ranges(spec: &str) -> Option<Vec<RangeInclusive<usize>>> {
    let mut ranges = Vec::new();
    for token in spec.split(',') {
        let part = token.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((lo_s, hi_s)) = part.split_once('-') {
            let lo = if lo_s.is_empty() {
                1
            } else {
                lo_s.parse::<usize>().ok()?
            };
            let hi = if hi_s.is_empty() {
                usize::MAX
            } else {
                hi_s.parse::<usize>().ok()?
            };
            if lo == 0 || hi < lo {
                return None;
            }
            ranges.push(lo..=hi);
        } else {
            let p = part.parse::<usize>().ok()?;
            if p == 0 {
                return None;
            }
            ranges.push(p..=p);
        }
    }
    if ranges.is_empty() {
        None
    } else {
        Some(ranges)
    }
}

fn parse_cups_page_ranges(options: &str) -> Option<Vec<RangeInclusive<usize>>> {
    for token in options.split_whitespace() {
        if let Some(val) = token.strip_prefix("page-ranges=") {
            return parse_page_ranges(val);
        }
    }
    None
}

fn parse_args(args: &[String]) -> Result<Mode, String> {
    let mut config = load_config(Path::new(DEFAULT_CONF_PATH));
    if args.get(1).is_some_and(|a| a.starts_with('-')) {
        let mut input: Option<String> = None;
        let mut output: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--input" | "-i" => {
                    i += 1;
                    input = Some(args.get(i).ok_or("--input requires a value")?.clone());
                }
                "--output" | "-o" => {
                    i += 1;
                    output = Some(args.get(i).ok_or("--output requires a value")?.clone());
                }
                "--margin" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--margin requires a value")?;
                    let parsed = raw
                        .parse::<f64>()
                        .map_err(|_| format!("invalid --margin: {raw}"))?;
                    if !parsed.is_finite() || !(0.0..=36.0).contains(&parsed) {
                        return Err("--margin must be finite and between 0 and 36 pt".into());
                    }
                    config.margin_pt = parsed;
                }
                "--dpi" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--dpi requires a value")?;
                    let parsed = raw
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --dpi: {raw}"))?;
                    if !(50..=300).contains(&parsed) {
                        return Err("--dpi must be between 50 and 300".into());
                    }
                    config.detect_dpi = parsed;
                }
                "--page-ranges" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--page-ranges requires a value")?;
                    config.page_ranges = Some(
                        parse_page_ranges(raw)
                            .ok_or_else(|| format!("invalid --page-ranges: {raw}"))?,
                    );
                }
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }
        return Ok(Mode::Cli {
            input: input.ok_or("missing --input")?,
            output: output.ok_or("missing --output")?,
            config,
        });
    }

    // Standard CUPS filter invocation: prog job-id user title copies options [file]
    if args.len() == 6 || args.len() == 7 {
        config.page_ranges = parse_cups_page_ranges(&args[5]);
        return Ok(Mode::CupsFilter {
            job_id: args[1].clone(),
            input_path: args.get(6).cloned(),
            config,
        });
    }

    Err(format!(
        "usage:\n  CUPS filter: {} job-id user title copies options [file]\n  CLI:         {} --input <path|-> --output <path|-> [--margin <pt>] [--dpi <dpi>] [--page-ranges <spec>]",
        args[0], args[0]
    ))
}

fn read_input(path: Option<&str>) -> io::Result<Vec<u8>> {
    let limit = (MAX_INPUT_BYTES + 1) as u64;
    let mut buf = Vec::new();
    match path {
        None | Some("-") => {
            io::stdin().take(limit).read_to_end(&mut buf)?;
        }
        Some(p) => {
            let file = fs::File::open(p)?;
            if let Ok(meta) = file.metadata()
                && meta.len() > MAX_INPUT_BYTES as u64
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "input file size ({} bytes) exceeds limit ({MAX_INPUT_BYTES} bytes)",
                        meta.len()
                    ),
                ));
            }
            file.take(limit).read_to_end(&mut buf)?;
        }
    }
    if buf.len() > MAX_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("input exceeds limit ({MAX_INPUT_BYTES} bytes)"),
        ));
    }
    Ok(buf)
}

fn write_output(path: Option<&str>, data: &[u8]) -> io::Result<()> {
    match path {
        None | Some("-") => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(data)?;
            stdout.flush()
        }
        Some(p) => fs::write(p, data),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mode = match parse_args(&args) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("ERROR: label-crop: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let (job_label, input_path, output_path, config) = match mode {
        Mode::CupsFilter {
            job_id,
            input_path,
            config,
        } => (format!("job {job_id}"), input_path, None, config),
        Mode::Cli {
            input,
            output,
            config,
        } => ("cli".to_string(), Some(input), Some(output), config),
    };

    let raw = match read_input(input_path.as_deref()) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("ERROR: label-crop ({job_label}): read failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let result = match process_bytes(&raw, &config) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("ERROR: label-crop ({job_label}): {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = write_output(output_path.as_deref(), &result.pdf_bytes) {
        eprintln!("ERROR: label-crop ({job_label}): write failed: {err}");
        return ExitCode::FAILURE;
    }

    eprintln!(
        "INFO: label-crop ({job_label}): emitted {}/{} page(s) as 4x6 PDF ({} bytes)",
        result.emitted_pages,
        result.input_pages,
        result.pdf_bytes.len()
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cups_page_ranges_option() {
        let ranges =
            parse_cups_page_ranges("media=na_letter_8.5x11in page-ranges=1,3-4 sides=one-sided")
                .expect("page-ranges");
        assert_eq!(ranges, vec![1..=1, 3..=4]);
        assert!(parse_page_ranges("0").is_none());
        assert!(parse_page_ranges("4-2").is_none());
        assert_eq!(parse_page_ranges("2-"), Some(vec![2..=usize::MAX]));
    }

    #[test]
    fn parses_cups_and_cli_args() {
        let cups: Vec<String> = [
            "label-crop",
            "42",
            "mobile",
            "Amazon Return",
            "1",
            "page-ranges=2",
            "/var/spool/cups/d00042-001",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match parse_args(&cups).expect("cups args") {
            Mode::CupsFilter {
                job_id,
                input_path,
                config,
            } => {
                assert_eq!(job_id, "42");
                assert_eq!(input_path.as_deref(), Some("/var/spool/cups/d00042-001"));
                assert_eq!(config.page_ranges, Some(vec![2..=2]));
            }
            Mode::Cli { .. } => panic!("expected CUPS mode"),
        }

        // Short flags -i and -o must enter CLI mode.
        let cli_short: Vec<String> = [
            "label-crop",
            "-i",
            "in.pdf",
            "-o",
            "out.pdf",
            "--margin",
            "6",
            "--dpi",
            "150",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match parse_args(&cli_short).expect("short cli args") {
            Mode::Cli {
                input,
                output,
                config,
            } => {
                assert_eq!(input, "in.pdf");
                assert_eq!(output, "out.pdf");
                assert!((config.margin_pt - 6.0).abs() < 1e-6);
                assert_eq!(config.detect_dpi, 150);
            }
            Mode::CupsFilter { .. } => panic!("expected CLI mode"),
        }

        // Out-of-range --margin and --dpi must be rejected.
        let bad_margin: Vec<String> = [
            "label-crop",
            "-i",
            "in.pdf",
            "-o",
            "out.pdf",
            "--margin",
            "-5",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_args(&bad_margin).is_err());

        let bad_dpi: Vec<String> = ["label-crop", "-i", "in.pdf", "-o", "out.pdf", "--dpi", "0"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_args(&bad_dpi).is_err());
    }
}
