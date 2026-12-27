use anyhow::Result;
use clap::{Parser, Subcommand};
use xtask::{backup, ci, icons, package, perf, test, web};

#[derive(Parser)]
#[command(
    name = "cargo xtask",
    bin_name = "cargo xtask",
    about = "Build, test and operate Carnet"
)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Build the browser app and regenerate its assets.
    #[command(subcommand)]
    Web(web::Task),
    /// Render desktop and web icons from the SVG artwork.
    Icons {
        /// Defaults to assets/icon.
        #[arg(long)]
        output: Option<std::path::PathBuf>,
    },
    /// Record and analyze native performance traces.
    #[command(subcommand)]
    Perf(perf::Task),
    /// Capture, verify and restore PostgreSQL and S3 archives.
    #[command(subcommand)]
    Backup(backup::Task),
    /// Run recovery and browser drills.
    #[command(subcommand)]
    Test(test::Task),
    /// Build native installers.
    Package(package::Args),
    /// Compare tested merges and coordinate macOS builds.
    #[command(subcommand)]
    Ci(ci::Task),
}

fn main() -> Result<()> {
    match Cli::parse().task {
        Task::Web(task) => web::run(task),
        Task::Icons { output } => icons::render(output),
        Task::Perf(task) => perf::run(task),
        Task::Backup(task) => backup::run(task),
        Task::Test(task) => test::run(task),
        Task::Ci(task) => ci::run(task),
        Task::Package(args) => package::run(args),
    }
}

#[test]
fn command_tree_is_consistent() {
    use clap::CommandFactory;
    Cli::command().debug_assert();
}
