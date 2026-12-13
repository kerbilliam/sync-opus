mod sync;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "syncopus",
    version,
    about = "Mirror a directory, reencoding FLAC, WAV, and AIFF to Opus"
)]
struct Cli {
    /// Directory to read from
    #[arg(value_name = "SOURCE_DIR")]
    source: PathBuf,

    /// Directory to write to
    #[arg(value_name = "DESTINATION_DIR")]
    destination: PathBuf,

    /// Opus bitrate in kbps
    #[arg(
        short,
        long,
        default_value_t = 128,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    bitrate: u32,

    /// Parallel jobs (default: half of available CPUs, at least 1)
    #[arg(short, long, value_parser = parse_jobs)]
    jobs: Option<usize>,

    /// Do not copy embedded pictures when reencoding
    #[arg(short = 'n', long = "no-pictures")]
    no_pictures: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let options = sync::Options {
        source: cli.source,
        destination: cli.destination,
        bitrate: cli.bitrate,
        jobs: cli.jobs.unwrap_or_else(default_jobs),
        discard_pictures: cli.no_pictures,
    };

    match sync::run(options) {
        Ok(summary) => {
            println!(
                "encoded {}, copied {}, skipped {}, failed {}",
                summary.encoded, summary.copied, summary.skipped, summary.failed
            );
            if summary.failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("syncopus: {err}");
            ExitCode::from(1)
        }
    }
}

fn parse_jobs(value: &str) -> Result<usize, String> {
    let jobs: usize = value
        .parse()
        .map_err(|_| format!("invalid number of jobs '{value}'"))?;
    if jobs == 0 {
        Err("jobs must be at least 1".into())
    } else {
        Ok(jobs)
    }
}

fn default_jobs() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    (cores / 2).max(1)
}
