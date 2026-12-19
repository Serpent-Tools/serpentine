#![doc = include_str!(concat!(
    std::env!("CARGO_MANIFEST_DIR"),
    "/",
    std::env!("CARGO_PKG_README")
))]
#![cfg_attr(
    feature = "_bench",
    expect(unreachable_code, reason = "bench feature replaces main body")
)]

use std::borrow::Cow;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use clap::{CommandFactory, Parser};
use miette::{Context, IntoDiagnostic};
use typed_path::{PlatformPath, PlatformPathBuf};

use crate::engine::cache::{self, CacheBackend};
use crate::engine::data_model::ExportOutcome;
use crate::events::Reporter;
use crate::snek::span::VirtualFile;

mod engine;
mod events;
mod github_reporter;
mod plain;
mod snek;
#[cfg(test)]
mod test_support;
mod tui;

/// Serpentine is a workflow runner driven by its own DSL, snek.
#[derive(clap::Parser)]
#[command(version)]
struct Cli {
    /// Action to take
    #[command(subcommand)]
    command: Command,
}

/// Return the path to the cache directory to use
fn get_default_cache_dir() -> PlatformPathBuf {
    if let Some(project_dirs) = directories::ProjectDirs::from("org", "serpent-tools", "serpentine")
    {
        let cache_dir = project_dirs.cache_dir();
        PlatformPathBuf::from(cache_dir.as_os_str().as_encoded_bytes())
    } else {
        log::warn!("Failed to determine default cache location.");
        PlatformPathBuf::from("./serpentine_cache/")
    }
}

/// Subcommands for serpentine
#[derive(clap::Subcommand)]
enum Command {
    /// Run a serpentine pipeline
    Run(Run),
    /// Clear out serpentine's cache.
    ///
    /// This will delete the specified cache directory, as well as deleting serpentines docker volume.
    ///
    /// NOTE: Dropping the docker volume takes the container layers with it, so this invalidates
    /// every cache on the system and not just the one named here. Standalone caches are the
    /// exception, as they carry the layer diffs themselves and can re-import them.
    Clean {
        /// The cache directory to clean
        cache: Option<PathBuf>,
    },
    /// For debugging, will print out the IR, and DAG of the given pipeline.
    ///
    /// This will use a more readable format than the one printed to logs.
    Debug {
        /// Pipeline to print IR and graph for
        pipeline: PathBuf,
    },
}

/// Arguments for the run command
#[derive(clap::Args)]
struct Run {
    /// The pipeline to use
    #[arg(short, long, default_value = "./main.snek")]
    pipeline: PathBuf,
    /// The entry point to use for the pipeline
    #[arg(short, long, default_value = "DEFAULT")]
    entry_point: String,
    /// How to render progress.
    #[arg(long, value_enum, default_value = "auto")]
    output: OutputKind,
    /// Where to put the pipelines return value, if anywhere.
    #[arg(long, short)]
    location: Option<PathBuf>,
    /// Which cache backend to use.
    #[arg(short, long, value_enum, default_value = "auto")]
    cache_backend: CacheBackendKind,
    /// Location of the cache directory, if cache backend is `auto` or `fs`
    ///
    /// This can be useful to set in CI, or per project if you are running multiple serpentine
    /// instances at once as some caching features are racing (this will only ever lead to cache
    /// misses, never corruption).
    #[arg(long)]
    cache_folder: Option<PathBuf>,
    /// Also export container layers, and any other external data referenced by the cache to the
    /// cache directory.
    ///
    /// This is intended for use with CI, or generally when the cache needs to be transferred
    /// between systems.
    #[arg(long)]
    standalone_cache: bool,
    /// The containerd namespace to use.
    ///
    /// This is mostly only useful for temporarily disabling the snapshot caches (unless
    /// --standalone-cache has been used).
    ///
    /// NOTE: Serpentine already ensures that multiple instance cooperate in regards to containerd.
    #[arg(long, default_value = "serpentine")]
    containerd_namespace: String,
    /// Limit of the number of parallel exec jobs allowed to run
    ///
    /// Due to most build systems already using all available cores it usually smart to set this to
    /// a smaller value, at least when first priming caches.
    #[arg(short, long, default_value_t = 2)]
    jobs: usize,
}

/// How serpentine renders a run's progress.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OutputKind {
    /// Pick from the environment: `github` under GitHub Actions, `plain` under any other CI or
    /// when stdout is not a terminal, and `tui` otherwise.
    Auto,
    /// The live progress view.
    Tui,
    /// Log lines and captured command output on stdout.
    Plain,
    /// Command output and warnings on stdout, plus a GitHub Actions step summary.
    Github,
    /// Render nothing; the run still writes its log file.
    None,
}

/// Where serpentine stores a run's cache.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CacheBackendKind {
    /// Pick from the environment: `Github` on gha, `fs` otherwise.
    Auto,
    /// Cache files and layers to the local file system specified by `--cache-folder`
    Fs,
    /// Uses gha cache, only available in github actions.
    Github,
    /// Dont use any cache.
    None,
}

impl CacheBackendKind {
    /// Whether this backend can be used in the current environment.
    fn available(self) -> bool {
        match self {
            Self::Auto | Self::Fs | Self::None => true,
            Self::Github => cache::GithubActionsBackend::available(),
        }
    }
}

/// How serpentine produces output.
///
/// Every mode but [`OutputKind::None`] is a consumer draining the run's events on its own thread;
/// they differ only in how they render them.
struct OutputMode {
    /// A handle to the reporter
    reporter: Reporter,
    /// Handle to the consumer thread
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OutputMode {
    /// Spawn `consumer` on its own thread to drain this run's events.
    fn spawn(consumer: fn(Receiver<events::SerpentineEvent>)) -> Self {
        let (reporter, receiver) = events::Reporter::channel();
        let handle = std::thread::spawn(move || consumer(receiver));

        Self {
            reporter,
            handle: Some(handle),
        }
    }

    /// Drop every event at the point it is emitted.
    fn none() -> Self {
        Self {
            reporter: Reporter::none(),
            handle: None,
        }
    }

    /// Get the reporter to use
    fn get_reporter(&self) -> Reporter {
        self.reporter.clone()
    }

    /// Shutdown this output mode
    fn shutdown(self) {
        if let Some(handle) = self.handle {
            self.reporter.lifecycle(events::Lifecycle::Stop);
            let _ = handle.join();
        }
    }
}

impl Run {
    /// Reject the flag combinations clap cannot express on its own.
    fn validate(&self) -> Result<(), clap::Error> {
        if self.cache_folder.is_some()
            && !matches!(
                self.cache_backend,
                CacheBackendKind::Auto | CacheBackendKind::Fs
            )
        {
            return Err(Cli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "--cache-folder can only be specified for `--cache-backend auto` or `--cache-backend fs`",
            ));
        }

        Ok(())
    }

    /// The consumer suggested by the environment serpentine is running under.
    fn detect_output() -> fn(Receiver<events::SerpentineEvent>) {
        let ci = ci_info::get();
        if ci.vendor == Some(ci_info::types::Vendor::GitHubActions) {
            github_reporter::start
        } else if ci.ci || !std::io::stdout().is_terminal() {
            plain::start
        } else {
            tui::start_tui
        }
    }

    /// Get the output mode to use
    fn get_output_mode(&self) -> OutputMode {
        match self.output {
            OutputKind::Auto => OutputMode::spawn(Self::detect_output()),
            OutputKind::Tui => OutputMode::spawn(tui::start_tui),
            OutputKind::Plain => OutputMode::spawn(plain::start),
            OutputKind::Github => OutputMode::spawn(github_reporter::start),
            OutputKind::None => OutputMode::none(),
        }
    }

    /// Get the cache to use
    fn get_cache_folder(&self) -> Cow<'_, PlatformPath> {
        if let Some(cache) = &self.cache_folder {
            Cow::Borrowed(PlatformPath::new(cache.as_os_str().as_encoded_bytes()))
        } else {
            Cow::Owned(get_default_cache_dir())
        }
    }

    /// The backend suggested by the environment serpentine is running under.
    ///
    /// Candidates are tried in priority order; `fs` works anywhere, so it ends the list. An
    /// explicit `--cache-folder` asks for a directory, which only `fs` can offer.
    fn detect_cache_backend(&self) -> CacheBackendKind {
        if self.cache_folder.is_some() {
            return CacheBackendKind::Fs;
        }

        [CacheBackendKind::Github, CacheBackendKind::Fs]
            .into_iter()
            .find(|kind| kind.available())
            .unwrap_or(CacheBackendKind::Fs)
    }

    /// Open the cache backend to use
    async fn get_cache_backend(&self) -> miette::Result<Arc<dyn CacheBackend + Send + Sync>> {
        let kind = match self.cache_backend {
            CacheBackendKind::Auto => self.detect_cache_backend(),
            kind => kind,
        };

        match kind {
            CacheBackendKind::Github => Ok(Arc::new(cache::GithubActionsBackend::new(
                format!("{:0>64}", crate::engine::cache::CACHE_COMPATIBILITY_VERSION)
                    .into_boxed_str(),
            )?)),
            CacheBackendKind::None => Ok(Arc::new(cache::NoneCacheBackend)),
            CacheBackendKind::Auto | CacheBackendKind::Fs => {
                let folder = self.get_cache_folder();
                let backend = cache::LocalCacheBackend::new(folder.clone().into_owned())
                    .await
                    .into_diagnostic()
                    .with_context(|| format!("opening the cache at {}", folder.display()))?;

                Ok(Arc::new(backend))
            }
        }
    }
}
/// Setup logging using `fern`.
fn setup_logging(reporter: events::Reporter) -> miette::Result<()> {
    let project_dirs = directories::ProjectDirs::from("org", "serpent-tools", "serpentine")
        .ok_or_else(|| miette::miette!("Failed to determine log directory"))?;

    let log_dir = project_dirs.data_local_dir().join("logs");

    let current_timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |timestamp| timestamp.as_secs());

    let log_file = log_dir.join(format!("{current_timestamp}.log"));
    println!("Saving logs in {}", log_file.display());

    std::fs::create_dir_all(&log_dir).map_err(|error| {
        miette::miette!(
            "Failed to create log directory {}: {}",
            log_dir.display(),
            error
        )
    })?;

    let log_dispatch = fern::Dispatch::new()
        .filter(|metadata| {
            // Filter out noisy docker logs
            if metadata.target().starts_with("serpentine") {
                true
            } else {
                metadata.level() <= log::Level::Info
            }
        })
        .chain(
            fern::Dispatch::new()
                .format(|out, message, record| {
                    out.finish(format_args!(
                        "[{}][{}] {}",
                        record.level(),
                        record.target(),
                        message
                    ));
                })
                .level(log::LevelFilter::Trace)
                .chain(
                    fern::log_file(log_file)
                        .map_err(|error| miette::miette!("Failed to open log file: {}", error))?,
                ),
        )
        .chain(
            fern::Dispatch::new()
                .level(log::LevelFilter::Debug)
                .chain(fern::Output::call(move |record| {
                    reporter.log(
                        record.level(),
                        record.target(),
                        record.args().to_string().into_boxed_str(),
                    );
                })),
        );

    log_dispatch
        .apply()
        .map_err(|error| miette::miette!("Failed to initialize logging: {}", error))?;
    Ok(())
}

fn main() -> miette::Result<()> {
    #[cfg(feature = "_bench")]
    {
        let mut criterion = criterion::Criterion::default().configure_from_args();
        snek::benchmarks::register(&mut criterion);
        #[cfg(feature = "_test_docker")]
        engine::benchmarks::register(&mut criterion);
        criterion.final_summary();
        return Ok(());
    }

    let command = Cli::parse();

    match command.command {
        Command::Run(run) => {
            if let Err(error) = run.validate() {
                error.exit();
            }
            handle_run(&run)
        }
        Command::Clean { cache } => clean_caches(&cache.map_or(get_default_cache_dir(), |path| {
            PlatformPathBuf::from(path.as_os_str().as_encoded_bytes())
        })),
        Command::Debug { pipeline } => snek::debug_pipeline(&pipeline),
    }
}

/// Clean out serpentine caches and docker state
fn clean_caches(cache: &PlatformPath) -> miette::Result<()> {
    let output_mode = OutputMode::spawn(plain::start);
    if let Err(err) = setup_logging(output_mode.get_reporter()) {
        eprintln!("Failed to setup logging: {err}");
    }

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .into_diagnostic()
        .context("starting the tokio runtime")
        .and_then(|runtime| {
            runtime.block_on(async {
                log::info!("Deleting {}", cache.display());
                let res = tokio::fs::remove_dir_all(
                    serpentine_internal::platform_to_std(cache)
                        .into_diagnostic()
                        .with_context(|| format!("cache path {} is not utf-8", cache.display()))?,
                )
                .await;

                if let Err(err) = res {
                    log::error!("Failed to delete folder: {err}");
                }

                engine::docker::delete_container_and_volume().await?;

                Ok(())
            })
        });

    output_mode.shutdown();
    result
}

/// Handle the `run` subcommand
fn handle_run(command: &Run) -> miette::Result<()> {
    let output_mode = command.get_output_mode();
    if let Err(error) = setup_logging(output_mode.get_reporter()) {
        eprintln!("Failed to initialize logging: {error}");
    }

    let result = run_pipeline(command, output_mode.get_reporter());

    // Rendered here so a consumer can put the diagnostic somewhere durable; miette still prints it
    // to stderr once this returns.
    if let Err(report) = &result {
        output_mode
            .get_reporter()
            .lifecycle(events::Lifecycle::Failed {
                report: format!("{report:?}").into_boxed_str(),
            });
    }

    log::info!("Executor returned, waiting for output mode to exit");
    output_mode.shutdown();

    match result {
        Ok(ExportOutcome::Saved) => Ok(()),
        Ok(ExportOutcome::Value(value)) => {
            println!("{value}");
            Ok(())
        }
        Ok(ExportOutcome::Unsaved(kind)) => {
            eprintln!("Unsaved artifact, {}.", kind.describe());
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Compile the pipeline and hand it to the executor
fn run_pipeline(command: &Run, reporter: Reporter) -> miette::Result<ExportOutcome> {
    log::info!("Compiling pipeline: {}", command.pipeline.display());
    let virtual_file = VirtualFile::new();
    let compiled = match snek::compile_graph(&virtual_file, &command.pipeline, &command.entry_point)
    {
        Ok(compiled) => compiled,
        Err(err) => {
            return Err(miette::Report::new(err).with_source_code(virtual_file.into_readonly()));
        }
    };

    log::info!("Executing pipeline");
    let total_nodes = compiled.graph.len();
    let pipeline = command.pipeline.display().to_string().into_boxed_str();
    reporter.lifecycle(events::Lifecycle::PipelineParsed {
        total_nodes,
        pipeline,
    });

    engine::run(compiled, reporter, command)
        .map_err(|err| err.with_source_code(virtual_file.into_readonly()))
}

#[cfg(test)]
#[cfg(feature = "_test_docker")]
mod tests {
    use std::io::Read;
    use std::path::PathBuf;

    use miette::IntoDiagnostic;
    use rstest::rstest;

    use crate::snek::span::VirtualFile;

    #[rstest]
    #[test_log::test]
    fn live_examples(#[files("../test_cases/live/**/*.snek")] path: PathBuf) -> miette::Result<()> {
        let virtual_file = VirtualFile::new();

        let result = crate::snek::compile_graph(&virtual_file, &path, "DEFAULT")
            .map_err(miette::Report::new)
            .and_then(|graph| {
                let cli = crate::Run {
                    pipeline: path.clone(),
                    output: crate::OutputKind::None,
                    location: None,
                    cache_folder: None,
                    cache_backend: crate::CacheBackendKind::None,
                    standalone_cache: false,
                    entry_point: "DEFAULT".into(),
                    jobs: 1,
                    containerd_namespace: "serpentine-test".into(),
                };

                crate::engine::run(graph, crate::events::Reporter::none(), &cli)
            });

        result
            .map_err(|err| err.with_source_code(virtual_file.into_readonly()))
            .map(|_| ())
    }

    #[test_log::test]
    fn export_file_test() -> miette::Result<()> {
        let virtual_file = VirtualFile::new();
        let path = PathBuf::from("../test_cases/export_files.snek");
        let mut temp_file = tempfile::NamedTempFile::new().into_diagnostic()?;

        let result = crate::snek::compile_graph(&virtual_file, &path, "DEFAULT")
            .map_err(miette::Report::new)
            .and_then(|graph| {
                let cli = crate::Run {
                    pipeline: path.clone(),
                    output: crate::OutputKind::None,
                    location: Some(temp_file.path().to_path_buf()),
                    cache_folder: None,
                    cache_backend: crate::CacheBackendKind::None,
                    standalone_cache: false,
                    entry_point: "DEFAULT".into(),
                    jobs: 1,
                    containerd_namespace: "serpentine-test".into(),
                };

                crate::engine::run(graph, crate::events::Reporter::none(), &cli)
            });

        result.map_err(|err| err.with_source_code(virtual_file.into_readonly()))?;

        let mut file_content = String::new();
        temp_file
            .read_to_string(&mut file_content)
            .into_diagnostic()?;
        assert_eq!(file_content, "hello world\n");

        Ok(())
    }

    #[rstest]
    #[test_log::test]
    fn live_fails(
        #[files("../test_cases/live_negative/**/*.snek")] path: PathBuf,
    ) -> miette::Result<()> {
        let virtual_file = VirtualFile::new();
        let graph = match crate::snek::compile_graph(&virtual_file, &path, "DEFAULT") {
            Ok(graph) => graph,
            Err(err) => {
                return Err(miette::Report::new(err).with_source_code(virtual_file.into_readonly()));
            }
        };

        let cli = crate::Run {
            pipeline: path.clone(),
            output: crate::OutputKind::None,
            location: None,
            cache_folder: None,
            cache_backend: crate::CacheBackendKind::None,
            standalone_cache: false,
            entry_point: "DEFAULT".into(),
            jobs: 1,
            containerd_namespace: "serpentine-test".into(),
        };

        let Err(err) = crate::engine::run(graph, crate::events::Reporter::none(), &cli) else {
            miette::bail!("Expected failure when running {path:?}, but it succeeded");
        };
        let err = err.with_source_code(virtual_file.into_readonly());

        let Some(name) = path.file_name() else {
            miette::bail!("Test case {path:?} has no file name");
        };
        crate::test_support::assert_error_snapshot!(name.to_string_lossy().into_owned(), err);

        Ok(())
    }
}
