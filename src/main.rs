use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

const DEFAULT_BASE_URL: &str = "https://neartoken.cc";
const DEFAULT_MODEL: &str = "Whiskers";
const QUESTION_ID: &str = "q1";

/// Semantic grep-like CLI powered by the cloud /v1/spotlight scoring API.
#[derive(Parser, Debug)]
#[command(name = "spotlight", version, about)]
struct Cli {
    /// Query string describing what to look for (sent as the spotlight probe)
    query: String,

    /// Input text to search. If omitted, reads from --file or stdin.
    text: Option<String>,

    /// Read input text from a file instead of positional text or stdin
    #[arg(short, long)]
    file: Option<PathBuf>,

    /// Source label sent to the API (defaults to file path, "cli-text", or "stdin")
    #[arg(short, long)]
    source: Option<String>,

    /// Minimum score required to match (inclusive)
    #[arg(short = 't', long, default_value_t = 0.5)]
    threshold: f64,

    /// Keep only the top N results (ranked by score descending)
    #[arg(short = 'k', long)]
    top: Option<usize>,

    /// Print the score before each matching line
    #[arg(long)]
    score: bool,

    /// Print 1-based original line numbers
    #[arg(short = 'n', long)]
    line_number: bool,

    /// Sort matching lines by score descending
    #[arg(long)]
    sort: bool,

    /// Select lines scoring below the threshold
    #[arg(short = 'v', long)]
    invert_match: bool,

    /// Only print a count of matching lines
    #[arg(short = 'c', long)]
    count: bool,

    /// Suppress normal output; exit 0 if any line matches, 1 otherwise
    #[arg(short = 'q', long)]
    quiet: bool,

    /// Include empty/whitespace-only lines when scoring
    #[arg(long)]
    keep_empty: bool,

    /// Output matching items as JSON
    #[arg(long)]
    json: bool,

    /// Maximum number of lines sent per API request
    #[arg(long, default_value_t = 100)]
    batch_size: usize,

    /// Maximum total characters of items sent per API request
    #[arg(long, default_value_t = 5000)]
    max_chars: usize,

    /// Number of concurrent API requests
    #[arg(short = 'j', long, default_value_t = 32)]
    concurrency: usize,

    /// Cloud spotlight API base URL
    #[arg(
        long,
        env = "SPOTLIGHT_BASE_URL",
        default_value = DEFAULT_BASE_URL
    )]
    base_url: String,

    /// API key (Bearer token) for the spotlight service
    #[arg(
        long,
        env = "SPOTLIGHT_API_KEY",
        hide_env_values = true
    )]
    api_key: String,

    /// Model name to use for scoring
    #[arg(
        long,
        env = "SPOTLIGHT_MODEL",
        default_value = DEFAULT_MODEL
    )]
    model: String,

    /// Request timeout in seconds
    #[arg(long, default_value_t = 60)]
    timeout: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputLine {
    line_number: usize,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct ScoredLine {
    line_number: usize,
    score: f64,
    text: String,
}

#[derive(Serialize)]
struct SpotlightRequest<'a> {
    model: &'a str,
    source: &'a str,
    items: Vec<&'a str>,
    questions: HashMap<&'static str, Question<'a>>,
}

#[derive(Serialize)]
struct Question<'a> {
    probe: &'a str,
}

#[derive(Deserialize)]
struct SpotlightResponse {
    answers: HashMap<String, Answer>,
}

#[derive(Deserialize)]
struct Answer {
    scores: Vec<f64>,
}

fn build_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1/spotlight") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/spotlight")
    }
}

fn read_input(cli: &Cli) -> Result<(String, String)> {
    if let Some(path) = &cli.file {
        if cli.text.is_some() {
            bail!("cannot specify both positional text and --file");
        }
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read input file '{}'", path.display()))?;
        let source = cli
            .source
            .clone()
            .unwrap_or_else(|| path.display().to_string());
        return Ok((content, source));
    }

    if let Some(text) = &cli.text {
        let source = cli.source.clone().unwrap_or_else(|| "cli-text".to_string());
        return Ok((text.clone(), source));
    }

    if io::stdin().is_terminal() {
        bail!("no input text provided (pass text argument, --file, or pipe via stdin)");
    }

    let mut buffer = String::new();
    io::stdin()
        .read_to_string(&mut buffer)
        .context("failed to read from stdin")?;
    let source = cli.source.clone().unwrap_or_else(|| "stdin".to_string());
    Ok((buffer, source))
}

fn parse_lines(input: &str, keep_empty: bool) -> Vec<InputLine> {
    input
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            if !keep_empty && line.trim().is_empty() {
                return None;
            }
            Some(InputLine {
                line_number: idx + 1,
                text: line.to_string(),
            })
        })
        .collect()
}

fn score_batch(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    model: &str,
    source: &str,
    query: &str,
    batch: &[InputLine],
) -> Result<Vec<f64>> {
    let mut questions = HashMap::with_capacity(1);
    questions.insert(QUESTION_ID, Question { probe: query });

    let req = SpotlightRequest {
        model,
        source,
        items: batch.iter().map(|l| l.text.as_str()).collect(),
        questions,
    };

    let resp = client
        .post(endpoint)
        .bearer_auth(api_key)
        .json(&req)
        .send()
        .with_context(|| format!("failed to send request to {endpoint}"))?;

    let status = resp.status();
    let body = resp
        .text()
        .context("failed to read response body from spotlight service")?;

    if !status.is_success() {
        bail!("spotlight API returned HTTP {status}: {body}");
    }

    parse_scores_response(&body, batch.len())
}

fn parse_scores_response(body: &str, expected_len: usize) -> Result<Vec<f64>> {
    let parsed: SpotlightResponse = serde_json::from_str(body)
        .with_context(|| format!("failed to parse spotlight response JSON: {body}"))?;

    let answer = parsed
        .answers
        .get(QUESTION_ID)
        .with_context(|| format!("spotlight response missing answers.{QUESTION_ID}"))?;

    if answer.scores.len() != expected_len {
        bail!(
            "spotlight returned {} scores for {} items",
            answer.scores.len(),
            expected_len
        );
    }

    Ok(answer.scores.clone())
}

fn filter_and_sort(
    mut scored: Vec<ScoredLine>,
    threshold: f64,
    invert_match: bool,
    sort: bool,
    top: Option<usize>,
) -> Vec<ScoredLine> {
    scored.retain(|item| {
        if invert_match {
            item.score < threshold
        } else {
            item.score >= threshold
        }
    });

    if sort || top.is_some() {
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
    }

    if let Some(n) = top {
        scored.truncate(n);
    }

    scored
}

fn format_line(item: &ScoredLine, show_score: bool, show_line_number: bool) -> String {
    let mut prefix = String::new();
    if show_line_number {
        prefix.push_str(&format!("{}:", item.line_number));
    }
    if show_score {
        prefix.push_str(&format!("[{:.3}] ", item.score));
    }
    format!("{prefix}{}", item.text)
}

fn split_batches(lines: &[InputLine], batch_size: usize, max_chars: usize) -> Vec<&[InputLine]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut cur_chars = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let line_chars = line.text.chars().count();
        let cur_len = idx - start;

        if cur_len > 0 && (cur_len >= batch_size || cur_chars.saturating_add(line_chars) > max_chars)
        {
            batches.push(&lines[start..idx]);
            start = idx;
            cur_chars = line_chars;
        } else {
            cur_chars = cur_chars.saturating_add(line_chars);
        }
    }

    if start < lines.len() {
        batches.push(&lines[start..]);
    }

    batches
}

fn score_batches(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    model: &str,
    source: &str,
    query: &str,
    batches: &[&[InputLine]],
    concurrency: usize,
) -> Result<Vec<Vec<f64>>> {
    if batches.is_empty() {
        return Ok(Vec::new());
    }

    let worker_count = concurrency.min(batches.len());
    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results: Mutex<Vec<(usize, Vec<f64>)>> = Mutex::new(Vec::with_capacity(batches.len()));
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);

    thread::scope(|s| {
        for _ in 0..worker_count {
            let next_idx = &next_idx;
            let failed = &failed;
            let results = &results;
            let first_err = &first_err;

            s.spawn(move || loop {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                match score_batch(client, endpoint, api_key, model, source, query, batches[idx]) {
                    Ok(scores) => {
                        results.lock().unwrap().push((idx, scores));
                    }
                    Err(err) => {
                        failed.store(true, Ordering::Relaxed);
                        let mut guard = first_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });

    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }

    let mut pairs = results.into_inner().unwrap();
    pairs.sort_by_key(|(idx, _)| *idx);
    Ok(pairs.into_iter().map(|(_, scores)| scores).collect())
}

fn run(cli: Cli) -> Result<ExitCode> {
    if cli.query.trim().is_empty() {
        bail!("query must not be empty");
    }
    if cli.api_key.trim().is_empty() {
        bail!("API key must not be empty (set SPOTLIGHT_API_KEY or pass --api-key)");
    }
    if cli.batch_size == 0 {
        bail!("--batch-size must be at least 1");
    }
    if cli.max_chars == 0 {
        bail!("--max-chars must be at least 1");
    }
    if cli.concurrency == 0 {
        bail!("--concurrency must be at least 1");
    }
    if !cli.threshold.is_finite() {
        bail!("--threshold must be a finite number");
    }

    let (input, source) = read_input(&cli)?;
    let lines = parse_lines(&input, cli.keep_empty);

    if lines.is_empty() {
        if !cli.quiet {
            if cli.count {
                println!("0");
            } else if cli.json {
                println!("[]");
            }
        }
        return Ok(ExitCode::from(1));
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(cli.timeout))
        .build()
        .context("failed to initialize HTTP client")?;
    let endpoint = build_endpoint(&cli.base_url);

    let batches = split_batches(&lines, cli.batch_size, cli.max_chars);
    let batch_scores = score_batches(
        &client,
        &endpoint,
        &cli.api_key,
        &cli.model,
        &source,
        &cli.query,
        &batches,
        cli.concurrency,
    )?;

    let mut scored = Vec::with_capacity(lines.len());
    for (batch, scores) in batches.iter().zip(batch_scores) {
        for (line, score) in batch.iter().zip(scores) {
            scored.push(ScoredLine {
                line_number: line.line_number,
                score,
                text: line.text.clone(),
            });
        }
    }

    let matches = filter_and_sort(
        scored,
        cli.threshold,
        cli.invert_match,
        cli.sort,
        cli.top,
    );

    if matches.is_empty() {
        if !cli.quiet {
            if cli.count {
                println!("0");
            } else if cli.json {
                println!("[]");
            }
        }
        return Ok(ExitCode::from(1));
    }

    if !cli.quiet {
        let mut out = io::BufWriter::new(io::stdout().lock());
        if cli.count {
            writeln!(out, "{}", matches.len())?;
        } else if cli.json {
            let json = serde_json::to_string_pretty(&matches)?;
            writeln!(out, "{json}")?;
        } else {
            for item in &matches {
                writeln!(out, "{}", format_line(item, cli.score, cli.line_number))?;
            }
        }
        out.flush()?;
    }

    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "spotlight: {err:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            build_endpoint("https://neartoken.cc"),
            "https://neartoken.cc/v1/spotlight"
        );
        assert_eq!(
            build_endpoint("https://neartoken.cc/"),
            "https://neartoken.cc/v1/spotlight"
        );
        assert_eq!(
            build_endpoint("https://neartoken.cc/v1/spotlight"),
            "https://neartoken.cc/v1/spotlight"
        );
    }

    #[test]
    fn parse_lines_preserves_numbers_and_filters_empty() {
        let input = "alpha\n\n  \nbeta\n";
        let skipped = parse_lines(input, false);
        assert_eq!(
            skipped,
            vec![
                InputLine {
                    line_number: 1,
                    text: "alpha".to_string()
                },
                InputLine {
                    line_number: 4,
                    text: "beta".to_string()
                },
            ]
        );

        let kept = parse_lines(input, true);
        assert_eq!(kept.len(), 4);
        assert_eq!(kept[1].line_number, 2);
    }

    #[test]
    fn parse_scores_response_validates_length() {
        let body = r#"{"answers":{"q1":{"scores":[0.9,0.2]}},"model":"whiskers-1.0.0"}"#;
        let scores = parse_scores_response(body, 2).unwrap();
        assert_eq!(scores, vec![0.9, 0.2]);
        assert!(parse_scores_response(body, 3).is_err());
    }

    #[test]
    fn filter_sort_top_and_invert() {
        let data = vec![
            ScoredLine {
                line_number: 1,
                score: 0.2,
                text: "a".to_string(),
            },
            ScoredLine {
                line_number: 2,
                score: 0.8,
                text: "b".to_string(),
            },
            ScoredLine {
                line_number: 3,
                score: 0.95,
                text: "c".to_string(),
            },
        ];

        let matched = filter_and_sort(data.clone(), 0.5, false, true, Some(1));
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].text, "c");

        let inverted = filter_and_sort(data, 0.5, true, false, None);
        assert_eq!(inverted.len(), 1);
        assert_eq!(inverted[0].text, "a");
    }

    #[test]
    fn format_line_options() {
        let item = ScoredLine {
            line_number: 12,
            score: 0.8765,
            text: "error: timeout".to_string(),
        };
        assert_eq!(format_line(&item, false, false), "error: timeout");
        assert_eq!(format_line(&item, true, false), "[0.876] error: timeout");
        assert_eq!(format_line(&item, false, true), "12:error: timeout");
        assert_eq!(format_line(&item, true, true), "12:[0.876] error: timeout");
    }

    #[test]
    fn split_batches_respects_char_and_line_limits() {
        let lines = vec![
            InputLine {
                line_number: 1,
                text: "aaaa".to_string(),
            },
            InputLine {
                line_number: 2,
                text: "bbbb".to_string(),
            },
            InputLine {
                line_number: 3,
                text: "你好世界!".to_string(), // 5 chars
            },
            InputLine {
                line_number: 4,
                text: "cccccccccccc".to_string(), // 12 chars (> max_chars)
            },
            InputLine {
                line_number: 5,
                text: "d".to_string(),
            },
        ];

        let by_chars = split_batches(&lines, 100, 8);
        assert_eq!(by_chars.len(), 4);
        assert_eq!(by_chars[0].len(), 2); // aaaa + bbbb = 8
        assert_eq!(by_chars[1].len(), 1); // 你好世界! = 5
        assert_eq!(by_chars[2].len(), 1); // cccccccccccc = 12 (kept standalone)
        assert_eq!(by_chars[3].len(), 1); // d = 1

        let by_lines = split_batches(&lines, 2, 5000);
        assert_eq!(by_lines.len(), 3);
        assert_eq!(by_lines[0].len(), 2);
        assert_eq!(by_lines[1].len(), 2);
        assert_eq!(by_lines[2].len(), 1);
    }
}
