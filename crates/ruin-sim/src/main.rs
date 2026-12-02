//! `ruin-sim`: run a seed, the smoke set, or random seeds in a loop. A failure prints the seed
//! and commit that replay it.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use ruin_sim::prng::{Prng, parse_seed};
use ruin_sim::{COMMIT, Options, Outcome, Target, run_seed};

#[derive(Parser)]
#[command(name = "ruin-sim", about = "Seeded randomized simulation testing for ruin")]
struct Cli {
    /// Run on a server instead of SQLite in memory: an admin URL (`postgres://...` or
    /// `mysql://...`); each seed creates its own database, dropped unless the seed fails.
    #[arg(long, global = true, env = "RUIN_SIM_URL")]
    url: Option<String>,
    /// Application writer threads running during every apply, each on its own connection
    /// (servers only). They write during statements, not only between them; what lands when
    /// varies, so a failure may need a few reruns of its seed.
    #[arg(long, global = true, default_value_t = 0)]
    threads: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one seed (a number, or a git commit hash). Replays exactly at the same commit.
    Run {
        seed: String,
        /// Rounds to run.
        #[arg(long, default_value_t = 200)]
        events_max: u64,
        /// Log every round and the SQL it ran.
        #[arg(short, long)]
        verbose: bool,
    },
    /// A fixed set of short seeds, for CI (seconds).
    Smoke,
    /// Random seeds, in parallel, with a progress line; failures go to a log file.
    Loop {
        /// Seeds to run (default 1000, or no limit with `--minutes`).
        #[arg(long)]
        runs: Option<u64>,
        #[arg(long, default_value_t = 300)]
        events_max: u64,
        /// Seeds run at once (default: one per CPU).
        #[arg(short, long)]
        jobs: Option<usize>,
        /// Where failing seeds are appended.
        #[arg(long, default_value = "ruin-sim-failures.log")]
        failures: PathBuf,
        /// Stop at the first failure instead of finishing the runs.
        #[arg(long)]
        stop_on_failure: bool,
        /// Rerun the seeds in a failure log (`seed=...` lines) instead of random ones.
        #[arg(long)]
        seeds_from: Option<PathBuf>,
        /// Stop starting seeds after this many minutes (seeds running then finish), whether or
        /// not `--runs` were reached: for a fixed time budget, as in scheduled CI.
        #[arg(long)]
        minutes: Option<f64>,
        /// Also write each failure as one JSON object a line (seed, commit, check, round,
        /// replay command, report), for tools that file issues.
        #[arg(long)]
        report: Option<PathBuf>,
        /// A seed still running after this many seconds counts as a failure (a hang): it is
        /// reported with its replay command, and the loop exits without waiting for it.
        #[arg(long, default_value_t = 300)]
        seed_timeout: u64,
    },
}

const SMOKE_SEEDS: u64 = 12;

/// `--threads`, for replay commands.
static THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn main() {
    let cli = Cli::parse();
    THREADS.store(cli.threads, Ordering::Relaxed);
    let looping = matches!(cli.command, Command::Loop { .. });
    // Failures are reported by the simulator; in a loop, crashes are too (their message is
    // caught), so the progress line isn't interrupted by panic output.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !looping && info.payload().downcast_ref::<ruin_sim::Failure>().is_none() {
            default_hook(info);
        }
    }));
    let target = cli.url.map(Target::Server).unwrap_or(Target::Sqlite);
    let code = match cli.command {
        Command::Run { seed, events_max, verbose } => {
            let Some(seed) = parse_seed(&seed) else {
                eprintln!("ruin-sim: not a seed: {seed} (a number or a commit hash)");
                std::process::exit(2);
            };
            let opts = Options { seed, events_max, verbose, threads: cli.threads };
            let started = Instant::now();
            let (outcome, kept) = run_seed(&target, &opts, |swarm| {
                eprintln!("SEED={seed} commit={COMMIT} on {} {swarm}", target.describe())
            });
            println!("{}", report(seed, events_max, &outcome, kept.as_deref(), started.elapsed()));
            outcome.exit_code()
        }
        Command::Smoke => {
            let mut worst = 0;
            for seed in 1..=SMOKE_SEEDS {
                let started = Instant::now();
                let (outcome, kept) = run_seed(
                    &target,
                    &Options { seed, events_max: 60, verbose: false, threads: cli.threads },
                    |_| {},
                );
                println!("{}", report(seed, 60, &outcome, kept.as_deref(), started.elapsed()));
                worst = worst.max(outcome.exit_code());
            }
            worst
        }
        Command::Loop {
            runs,
            events_max,
            jobs,
            failures,
            stop_on_failure,
            seeds_from,
            minutes,
            report,
            seed_timeout,
        } => {
            let seeds = match seeds_from {
                Some(path) => match std::fs::read_to_string(&path) {
                    Ok(text) => Some(logged_seeds(&text)),
                    Err(e) => {
                        eprintln!("ruin-sim: can't read {}: {e}", path.display());
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            let budget = minutes.map(|m| Duration::from_secs_f64(m.max(0.0) * 60.0));
            let runs = runs.unwrap_or(if budget.is_some() { u64::MAX } else { 1000 });
            let opts = LoopOptions {
                runs,
                events_max,
                jobs,
                log: failures,
                stop_on_failure,
                budget,
                report,
                seed_timeout: Duration::from_secs(seed_timeout.max(1)),
            };
            run_loop(&target, seeds, &opts)
        }
    };
    std::process::exit(code);
}

/// The distinct `seed=N` values in a failure log, in order.
fn logged_seeds(text: &str) -> Vec<u64> {
    let mut seeds = Vec::new();
    for word in text.split_whitespace() {
        if let Some(n) = word.strip_prefix("seed=").and_then(|n| n.parse::<u64>().ok())
            && !seeds.contains(&n)
        {
            seeds.push(n);
        }
    }
    seeds
}

/// One line for a passing seed; the failure, its details and how to replay it otherwise.
fn report(seed: u64, events_max: u64, outcome: &Outcome, kept: Option<&str>, took: Duration) -> String {
    let ms = took.as_millis();
    let kept = kept.map(|db| format!("\ndatabase kept for inspection: {db}")).unwrap_or_default();
    let mut replay_url = if kept.is_empty() { String::new() } else { " --url $RUIN_SIM_URL".to_string() };
    let threads = THREADS.load(Ordering::Relaxed);
    if threads > 0 {
        replay_url.push_str(&format!(" --threads {threads}"));
    }
    match outcome {
        Outcome::Passed(s) => format!(
            "ok   seed={seed} rounds={} applies={} refused={} statements={} rows={} during_apply={} crashes={} \
             ({ms} ms)",
            s.rounds, s.applies, s.reverted, s.statements, s.rows_written, s.concurrent_writes, s.crashes
        ),
        Outcome::Incorrect(f) => format!(
            "FAIL seed={seed} commit={COMMIT} round={} check: {}\n{}{kept}\nreplay: cargo run -p ruin-sim --{replay_url} run {seed} --events-max {} --verbose",
            f.round, f.check, f.detail, f.round
        ),
        Outcome::Crashed(msg) => format!(
            "CRASH seed={seed} commit={COMMIT}: {msg}{kept}\nreplay: cargo run -p ruin-sim --{replay_url} run {seed} --events-max {events_max} --verbose"
        ),
    }
}

/// Shared between the workers and the progress line.
struct Progress {
    done: AtomicU64,
    failed: AtomicU64,
    rounds: AtomicU64,
    during: AtomicU64,
    crashes: AtomicU64,
    stop: AtomicBool,
}

struct LoopOptions {
    runs: u64,
    events_max: u64,
    jobs: Option<usize>,
    log: PathBuf,
    stop_on_failure: bool,
    budget: Option<Duration>,
    report: Option<PathBuf>,
    seed_timeout: Duration,
}

/// A failure as one JSON line, for `--report`.
fn json_failure(target: &Target, seed: u64, events_max: u64, outcome: &Outcome, text: &str) -> String {
    let (kind, check, round) = match outcome {
        Outcome::Incorrect(f) => ("incorrect", f.check.to_string(), f.round),
        Outcome::Crashed(msg) => ("crash", msg.lines().next().unwrap_or("").to_string(), 0),
        Outcome::Passed(_) => ("passed", String::new(), 0),
    };
    let replay = text.lines().find_map(|l| l.strip_prefix("replay: ")).unwrap_or("");
    format!(
        "{{\"seed\":\"{seed}\",\"commit\":{},\"target\":{},\"events_max\":{events_max},\"kind\":\"{kind}\",\
         \"check\":{},\"round\":{round},\"threads\":{},\"replay\":{},\"report\":{}}}",
        json_str(COMMIT),
        json_str(&target.describe()),
        json_str(&check),
        THREADS.load(Ordering::Relaxed),
        json_str(replay),
        json_str(text)
    )
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A worker's current seed and when it started, if any.
type Running = Option<(u64, Instant)>;

fn run_loop(target: &Target, given: Option<Vec<u64>>, opts: &LoopOptions) -> i32 {
    let LoopOptions {
        runs,
        events_max,
        jobs,
        ref log,
        stop_on_failure,
        budget,
        report: ref report_path,
        seed_timeout,
    } = *opts;
    let threads = THREADS.load(Ordering::Relaxed);
    let jobs =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)).max(1);
    // Seeds are drawn outside the simulation, from the clock; each run is then fully determined.
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // The i-th seed, drawn when it is needed: a time budget may want far more than `--runs`
    // would be sensible to hold.
    let seeds: Arc<Option<Vec<u64>>> = Arc::new(given);
    let runs = seeds.as_ref().as_ref().map_or(runs, |s| s.len() as u64);
    let seed_at = move |seeds: &Option<Vec<u64>>, i: u64| -> Option<u64> {
        match seeds {
            Some(given) => given.get(i as usize).copied(),
            None => (i < runs).then(|| Prng::from_seed(base.wrapping_add(i)).next_u64()),
        }
    };
    let next = Arc::new(AtomicU64::new(0));
    let progress = Arc::new(Progress {
        done: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        rounds: AtomicU64::new(0),
        during: AtomicU64::new(0),
        crashes: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    });
    // (seed, report, JSON line).
    let failures: Arc<Mutex<Vec<(u64, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let tty = std::io::stderr().is_terminal();
    let started = Instant::now();
    let deadline = budget.map(|b| started + b);
    eprintln!(
        "ruin-sim loop: {} seeds x {events_max} rounds on {}, {jobs} jobs, commit {COMMIT}{}; failures -> {}",
        if runs == u64::MAX { "random".to_string() } else { runs.to_string() },
        target.describe(),
        budget.map(|b| format!(", for at most {:.1} min", b.as_secs_f64() / 60.0)).unwrap_or_default(),
        log.display()
    );

    // The seed each worker is running, and since when: the watchdog's view.
    let running: Arc<Mutex<Vec<Running>>> = Arc::new(Mutex::new(vec![None; jobs]));
    let workers: Vec<_> = (0..jobs)
        .map(|w| {
            let (seeds, next, progress, failures, running) =
                (seeds.clone(), next.clone(), progress.clone(), failures.clone(), running.clone());
            let target = target.clone();
            std::thread::spawn(move || {
                loop {
                    if progress.stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d)
                    {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(seed) = seed_at(&seeds, i) else { break };
                    let t = Instant::now();
                    running.lock().unwrap()[w] = Some((seed, t));
                    let (outcome, kept) =
                        run_seed(&target, &Options { seed, events_max, verbose: false, threads }, |_| {});
                    running.lock().unwrap()[w] = None;
                    if let Outcome::Passed(s) = &outcome {
                        progress.rounds.fetch_add(s.rounds, Ordering::Relaxed);
                        progress.during.fetch_add(s.concurrent_writes, Ordering::Relaxed);
                        progress.crashes.fetch_add(s.crashes, Ordering::Relaxed);
                    } else {
                        progress.failed.fetch_add(1, Ordering::Relaxed);
                        let text = report(seed, events_max, &outcome, kept.as_deref(), t.elapsed());
                        let json = json_failure(&target, seed, events_max, &outcome, &text);
                        failures.lock().unwrap().push((seed, text, json));
                        if stop_on_failure {
                            progress.stop.store(true, Ordering::Relaxed);
                        }
                    }
                    progress.done.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    let mut log_file = std::fs::OpenOptions::new().create(true).append(true).open(log).ok();
    let mut report_file =
        report_path.as_ref().and_then(|r| std::fs::OpenOptions::new().create(true).append(true).open(r).ok());
    let mut last_plain = Instant::now();
    // Workers whose seed hung: reported, and no longer waited for.
    let mut hung = vec![false; jobs];
    loop {
        for (w, slot) in running.lock().unwrap().iter().enumerate() {
            if let Some((seed, since)) = slot
                && !hung[w]
                && since.elapsed() >= seed_timeout
            {
                hung[w] = true;
                let outcome = Outcome::Crashed(format!(
                    "hung: still running after {}s (watchdog, --seed-timeout); a stage that never finishes, \
                     such as a batched step undone by a trigger",
                    seed_timeout.as_secs()
                ));
                let text = report(*seed, events_max, &outcome, None, since.elapsed());
                let json = json_failure(target, *seed, events_max, &outcome, &text);
                progress.failed.fetch_add(1, Ordering::Relaxed);
                progress.done.fetch_add(1, Ordering::Relaxed);
                failures.lock().unwrap().push((*seed, text, json));
                // The hung seed keeps its worker; the others go on (the process exits past it).
                if stop_on_failure {
                    progress.stop.store(true, Ordering::Relaxed);
                }
            }
        }
        let finished = workers.iter().zip(&hung).all(|(w, hung)| *hung || w.is_finished());
        // Failures print above the progress line and go to the log as they come in.
        let new: Vec<(u64, String, String)> = std::mem::take(&mut *failures.lock().unwrap());
        for (seed, text, json) in &new {
            if let Some(f) = report_file.as_mut() {
                let _ = writeln!(f, "{json}");
            }
            if tty {
                eprint!("\r\x1b[2K");
            }
            println!("{text}\n");
            if let Some(f) = log_file.as_mut() {
                let when = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let _ = writeln!(
                    f,
                    "# unix={when} commit={COMMIT} seed={seed} events_max={events_max}\n{text}\n"
                );
            }
        }
        let line = progress_line(&progress, runs, budget, started.elapsed());
        if tty {
            eprint!("\r\x1b[2K{line}");
            let _ = std::io::stderr().flush();
        } else if finished || last_plain.elapsed() >= Duration::from_secs(10) {
            eprintln!("{line}");
            last_plain = Instant::now();
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for (w, hung) in workers.into_iter().zip(&hung) {
        if !hung {
            let _ = w.join();
        }
    }
    if tty {
        eprintln!();
    }
    let (done, failed) = (progress.done.load(Ordering::Relaxed), progress.failed.load(Ordering::Relaxed));
    eprintln!(
        "{done} seeds, {failed} failed, {} rounds, {} writes during applies, {} crashes recovered, in {:.1}s{}",
        progress.rounds.load(Ordering::Relaxed),
        progress.during.load(Ordering::Relaxed),
        progress.crashes.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64(),
        if failed > 0 { format!("; failing seeds appended to {}", log.display()) } else { String::new() }
    );
    if failed > 0 { 1 } else { 0 }
}

/// `[#####.....] 1234/3000 seeds  2 failed  57.1 seeds/s  eta 0:31`; with a time budget and
/// no seed limit, the bar and eta follow the clock.
fn progress_line(p: &Progress, runs: u64, budget: Option<Duration>, elapsed: Duration) -> String {
    let done = p.done.load(Ordering::Relaxed);
    let failed = p.failed.load(Ordering::Relaxed);
    const WIDTH: u64 = 30;
    let rate = done as f64 / elapsed.as_secs_f64().max(0.001);
    if let (Some(b), u64::MAX) = (budget, runs) {
        let (total, spent) = (b.as_secs().max(1), elapsed.as_secs().min(b.as_secs()));
        let filled = (spent * WIDTH / total).min(WIDTH);
        let left = total - spent;
        return format!(
            "[{}{}] {done} seeds  {failed} failed  {rate:.1} seeds/s  {}:{:02} left",
            "#".repeat(filled as usize),
            ".".repeat((WIDTH - filled) as usize),
            left / 60,
            left % 60
        );
    }
    let filled = (done * WIDTH).checked_div(runs).unwrap_or(WIDTH).min(WIDTH);
    let eta = if rate > 0.0 { ((runs - done) as f64 / rate) as u64 } else { 0 };
    format!(
        "[{}{}] {done}/{runs} seeds  {failed} failed  {rate:.1} seeds/s  eta {}:{:02}",
        "#".repeat(filled as usize),
        ".".repeat((WIDTH - filled) as usize),
        eta / 60,
        eta % 60
    )
}
