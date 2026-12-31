//! Finding the project and its configuration, and running the pipeline on
//! it.

use std::{env, path::Path, sync::Arc};

use anyhow::{Context, Result, bail};
use log::{debug, info, log_enabled, warn};
use zenith_config::{CONFIG_FILE_NAME, Config, ConfigError, InvalidFile, LoadError};
use zenith_contracts::{
    Baseline, Contract, ContractReport, Exemptions, Graphs, Suggestion, UnusedSuppression,
};
use zenith_diagnostics::{Diagnostic, ReportKind, SourceMap, message};
use zenith_pipeline::{
    ConfigWalk, FileError, FileErrorKind, LANGUAGES, Pipeline, Session, StageKind,
};
use zenith_utils::fs::{FileSystem, adjust_canonicalisation, disk};

use crate::{Reported, cli::GlobalArgs, reporting, version::version};

/// Open a session for the project that the global options point at.
///
/// The configuration file is `--config`, or `zenith.toml` in `--root`, or else
/// the nearest `zenith.toml` in or above the current directory, or the root's
/// that lists it among its members. The root is
/// `--root`, or else the directory of the configuration file. A project
/// without a configuration file is rooted at the current directory, and uses
/// the defaults. With `--tracked`, only the files that git tracks are scanned.
/// The session keeps a parse cache, unless `--no-cache` or the configuration
/// turns it off.
pub(crate) fn open(global: &GlobalArgs) -> Result<Session> {
    open_in(global, disk().clone())
}

/// [`open`] the project in `file_system`.
fn open_in(global: &GlobalArgs, file_system: Arc<dyn FileSystem>) -> Result<Session> {
    // 1. Find the configuration file, if there is one.
    let cwd = env::current_dir().with_context(|| message!(cli_current_dir))?;
    let config_path = match (&global.config, &global.root) {
        (Some(config), _) if !file_system.is_file(config) => {
            bail!(message!(cli_config_not_found, path = config.display()));
        }
        (Some(config), _) => Some(config.clone()),
        (None, Some(root)) => {
            Some(root.join(CONFIG_FILE_NAME)).filter(|path| file_system.is_file(path))
        }
        (None, None) => Config::discover(&*file_system, &cwd),
    };

    // 2. Find the project root.
    let root = match (&global.root, &config_path) {
        (Some(root), _) => root.as_path(),
        // A bare file name, e.g. `--config zenith.toml`, has an empty parent.
        (None, Some(config)) => {
            config.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(&cwd)
        }
        (None, None) => &cwd,
    };
    if !file_system.is_dir(root) {
        bail!(message!(cli_root_not_a_directory, root = root.display()));
    }
    let root = file_system.adjust_canonicalisation(root);
    debug!("project root: {}", root.display());

    // 3. Load the configuration, or use the defaults.
    let config = match &config_path {
        Some(path) => {
            debug!("configuration: {}", path.display());
            load(&*file_system, path, &root)?
        }
        None => {
            debug!("no `{CONFIG_FILE_NAME}` found; using the defaults");
            Config::defaults(LANGUAGES)
        }
    };

    // 4. Keep a parse cache for this version of zenith, unless it is turned
    //    off.
    let mut session = Session::with_file_system(root, file_system, config);
    session.tracked_only = global.tracked;
    if !global.no_cache {
        session.cache = session.cache_settings(&version().to_string());
    }
    Ok(session)
}

/// Build the graph of the project of `project` as it is in `commit`, the
/// file system of the commit that `reference` names: rooted at the same path,
/// and configured by the configuration file at the same path, or by the one
/// in that root, or else by the defaults. A configuration file outside the
/// repository configures it as it is.
///
/// Every file of the commit is scanned, and nothing is said of them: what is
/// wrong with another commit's files is not the working tree's to fix. The
/// parse cache is only read, so the working tree's entries stay. The errors
/// name the reference.
pub(crate) fn build_at(
    global: &GlobalArgs,
    project: &Session,
    commit: Arc<dyn FileSystem>,
    reference: &str,
) -> Result<Session> {
    // 1. Find the root and the configuration file at the same paths in the
    //    commit.
    if !commit.is_dir(&project.root) {
        bail!(message!(cli_graph_diff_no_root, reference));
    }
    let config = project.config.root_file().map(|file| adjust_canonicalisation(&file.path));
    let global = GlobalArgs {
        config: config.filter(|path| commit.is_file(path)),
        root: Some(project.root.clone()),
        tracked: false,
        ..global.clone()
    };

    // 2. Build the graph, without reporting on the files.
    let failed = || message!(cli_graph_diff_failed, reference);
    let mut session = open_in(&global, commit).with_context(failed)?;
    Pipeline::standard().run_until(&mut session, StageKind::Graph).with_context(failed)?;
    session.narrow();
    if session.files.is_empty() {
        bail!(message!(cli_graph_diff_no_source_files, reference));
    }
    Ok(session)
}

/// Run the standard pipeline on `session`, up to and including the `last`
/// stage, keep only the problems of the files in its scope, and warn about
/// those that could not be read or parsed. Returns
/// the pipeline, which knows how long each stage took.
///
/// A graph without source files is an error: the root is most likely wrong,
/// and every path selector would fail to match.
pub(crate) fn run_until(session: &mut Session, last: StageKind) -> Result<Pipeline> {
    let mut pipeline = Pipeline::standard();
    pipeline.run_until(session, last)?;
    keep_problems_in_scope(session);

    if last >= StageKind::Graph {
        if session.files.is_empty() {
            bail!(message!(cli_no_source_files, root = session.root.display()));
        }
        let (files, imports) = (session.files.len(), session.graph.detail_count());
        info!("{}", message!(cli_indexed, files, imports));
        if session.cache.is_some() {
            info!("{}", message!(cli_reused_from_cache, files = session.stats.cached_files));
        }
        match session.stats.non_literal_imports {
            0 => {}
            imports => info!("{}", message!(cli_non_literal_imports, imports)),
        }
    }
    Ok(pipeline)
}

/// Update `session`, whose graph `pipeline` built, with the source files at
/// `changed`, whose contents have changed since, as
/// [`Pipeline::update`] does, keep only the problems of the files in its
/// scope, and warn about those that could not be read or parsed.
pub(crate) fn update(
    session: &mut Session,
    pipeline: &mut Pipeline,
    changed: &[u32],
) -> Result<()> {
    pipeline.update(session, changed)?;
    keep_problems_in_scope(session);
    info!("{}", message!(cli_updated, files = changed.len()));
    Ok(())
}

/// Keep only the problems of the files in the scope of `session`, and warn
/// about those that could not be read or parsed.
fn keep_problems_in_scope(session: &mut Session) {
    session.narrow();
    report_file_errors(&mut SourceMap::with_root(&session.root), &session.file_errors);
}

/// Compile the contracts of the session's configuration whose ids are in
/// `ids`, or every contract if there are none, against its graph. An unknown
/// id is an error. So are the contracts' errors, which are reported in the
/// context of the configuration file.
pub(crate) fn compile_contracts<'s>(
    session: &'s Session,
    ids: &[String],
) -> Result<Vec<Contract<'s>>> {
    let configs = &session.config.contracts;
    for id in ids {
        if session.config.contract(id).is_none() {
            let known: Vec<_> = configs.iter().map(|config| format!("`{}`", config.id)).collect();
            match known.as_slice() {
                [] => bail!(message!(cli_unknown_contract_without_contracts, id)),
                known => bail!(message!(cli_unknown_contract, id, contracts = known.join(", "))),
            }
        }
    }
    let selected = configs.iter().filter(|config| ids.is_empty() || ids.contains(&config.id));
    Contract::compile_all(selected, &session.graph, &session.workspace).map_err(|errors| {
        let (sources, config) = session.sources();
        let reports = errors.iter().map(|error| {
            let contract = session.config.contract(&error.contract.0);
            error.report_in(ReportKind::Error, contract.and_then(|contract| config.of(contract)))
        });
        Reported { sources, reports: reports.collect() }.into()
    })
}

/// Read the baseline of `session`, if it has one and it isn't `ignored`, and
/// say that it is used, and if it has merge conflict markers.
pub(crate) fn baseline(session: &Session, ignored: bool) -> Result<Option<Baseline>> {
    if ignored {
        return Ok(None);
    }
    let baseline = Baseline::load(&session.baseline_path())?;
    if let Some(baseline) = &baseline {
        let shown = &session.config.baseline.path;
        info!("{}", message!(cli_using_baseline, path = shown));
        if baseline.conflicted {
            warn!("{}", message!(cli_baseline_conflicted, path = shown));
        }
    }
    Ok(baseline)
}

/// The graphs of `session` that its contracts check against.
pub(crate) fn graphs(session: &Session) -> Graphs<'_> {
    Graphs::new(&session.graph, session.graph_through_reexports.as_ref())
}

/// Check `contracts` against the graphs of `session`, as
/// [`Contract::check_all`] does, without the imports that its suppressions
/// and the `baseline` leave out, and find the suppressions that had no
/// effect.
pub(crate) fn check<'c, 's>(
    contracts: &[Contract<'c>],
    session: &'s Session,
    baseline: Option<&'s Baseline>,
) -> (Vec<ContractReport<'c>>, Vec<UnusedSuppression<'s>>) {
    let exemptions = Exemptions { suppressions: &session.suppressions, baseline };
    let checked = Contract::check_all(contracts, graphs(session), &session.workspace, &exemptions);
    let unused = UnusedSuppression::find(&session.config, &exemptions, &checked);
    (checked, unused)
}

/// Load the configuration file at `path` in `file_system`, with the files it
/// is split over, under the project `root`. An invalid file is reported, with
/// its path relative to the root if it is inside it.
fn load(file_system: &dyn FileSystem, path: &Path, root: &Path) -> Result<Config> {
    match Config::load(file_system, path, root, LANGUAGES, &ConfigWalk) {
        Ok(config) => Ok(config),
        Err(LoadError::Invalid { files }) => {
            let mut sources = SourceMap::with_root(root);
            let mut reports = Vec::new();
            for InvalidFile { path, contents, errors } in files {
                let source = sources.add_file(&path, contents);
                let report = |error: &ConfigError| error.report_in(ReportKind::Error, Some(source));
                reports.extend(errors.iter().map(report));
            }
            Err(Reported { sources, reports }.into())
        }
        Err(error) => Err(error.into()),
    }
}

/// Warn about the files that could not be read or parsed in full. A syntax
/// error is shown in context.
fn report_file_errors(sources: &mut SourceMap, errors: &[FileError]) {
    let reports: Vec<_> = errors
        .iter()
        .map(|error| {
            // Only a syntax error is shown in context, so only its file is
            // read.
            let source = match error.kind {
                FileErrorKind::Syntax(_) => sources.file(&error.file),
                FileErrorKind::Read(_) => None,
            };
            error.report(source)
        })
        .collect();
    reporting::emit(sources, &reports);
}

/// Run the pipeline on `session` up to the graph that contracts are suggested
/// from, through re-exports if the suggested contracts see through them, and
/// warn about the imports that could not be resolved.
pub(crate) fn build_graph_for_suggestions(session: &mut Session) -> Result<()> {
    if Suggestion::needs_graph_through_reexports(&session.config) {
        session.build_graph_through_reexports();
    }
    run_until(session, StageKind::Graph)?;
    warn_about_unresolved(session);
    Ok(())
}

/// Warn about the imports of `session` that could not be resolved, and list
/// them with `-v`.
pub(crate) fn warn_about_unresolved(session: &Session) {
    let imports = session.unresolved.len();
    if imports == 0 {
        return;
    }
    let mut sources = SourceMap::with_root(&session.root);
    let listed = log_enabled!(log::Level::Info);
    if listed {
        for import in &session.unresolved {
            let unresolved = message!(
                cli_unresolved_import,
                specifier = import.import.specifier,
                location = import.location(&mut sources),
                reason = import.reason
            );
            info!("{unresolved}");
        }
    }
    match listed {
        true => warn!("{}", message!(cli_unresolved, imports)),
        false => warn!("{}", message!(cli_unresolved_unlisted, imports)),
    }
}
