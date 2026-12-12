use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;

use anyhow::Error;
use cargo_metadata::diagnostic::DiagnosticLevel;
use cargo_metadata::{CrateType, MetadataCommand, Package, Target, TargetKind};
use docsrs_metadata::Metadata as DocsrsMetadata;
use remove_dir_all::remove_dir_all;
use rustwide::cmd::{CommandError, ProcessLinesActions, SandboxBuilder};
use rustwide::logging::LogStorage;
use rustwide::{Build, PrepareError};

use crate::crates::Crate;
use crate::experiments::CapLints;
use crate::prelude::*;
use crate::results::DiagnosticCode;
use crate::results::{BrokenReason, FailureReason, TestResult};
use crate::runner::tasks::TaskCtx;
use crate::runner::OverrideResult;

pub(crate) fn failure_reason(err: &Error) -> FailureReason {
    if let Some(reason) = err.downcast_ref::<FailureReason>() {
        reason.clone()
    } else if let Some(command_error) = err.downcast_ref::<CommandError>() {
        match command_error {
            CommandError::NoOutputFor(_)
            | CommandError::Timeout(_)
            | CommandError::KillAfterTimeoutFailed(_) => FailureReason::Timeout,
            CommandError::SandboxOOM => FailureReason::OOM,
            CommandError::SandboxImagePullFailed(_)
            | CommandError::SandboxImageMissing(_)
            | CommandError::SandboxContainerCreate(_)
            | CommandError::WorkspaceNotMountedCorrectly
            | CommandError::InvalidDockerInspectOutput(_) => FailureReason::Docker,
            CommandError::IO(io) => match io.kind() {
                ErrorKind::OutOfMemory => FailureReason::OOM,
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::TooManyLinks => {
                    FailureReason::NoSpace
                }
                _ => FailureReason::Unknown,
            },
            CommandError::ExecutionFailed { .. } | _ => FailureReason::Unknown,
        }
    } else {
        FailureReason::Unknown
    }
}

pub(super) fn detect_broken<T>(res: Result<T, Error>) -> Result<T, Error> {
    match res {
        Ok(ok) => Ok(ok),
        Err(err) => {
            if let Some(error) = err.downcast_ref() {
                let reason = match *error {
                    PrepareError::MissingCargoToml => {
                        TestResult::BrokenCrate(BrokenReason::CargoToml)
                    }
                    PrepareError::InvalidCargoTomlSyntax => {
                        TestResult::BrokenCrate(BrokenReason::CargoToml)
                    }
                    PrepareError::BrokenDependencies(_) => {
                        TestResult::BrokenCrate(BrokenReason::BrokenDependencies)
                    }
                    PrepareError::YankedDependencies(_) => {
                        TestResult::BrokenCrate(BrokenReason::Yanked)
                    }
                    PrepareError::MissingDependencies(_) => {
                        TestResult::BrokenCrate(BrokenReason::MissingDependencies)
                    }
                    PrepareError::InvalidCargoLock(_) => {
                        TestResult::BrokenCrate(BrokenReason::InvalidCargoLock)
                    }
                    PrepareError::PrivateGitRepository => {
                        TestResult::BrokenCrate(BrokenReason::MissingGitRepository)
                    }
                    PrepareError::PathEscapesSource(_)
                    | PrepareError::InvalidArchiveEntry { .. } => {
                        TestResult::BrokenCrate(BrokenReason::Unknown)
                    }
                    _ => {
                        let reason = failure_reason(&err);
                        if reason.is_spurious() || matches!(reason, FailureReason::Unknown) {
                            TestResult::PrepareFail(reason)
                        } else {
                            TestResult::BrokenCrate(BrokenReason::Unknown)
                        }
                    }
                };

                Err(err.context(OverrideResult(reason)))
            } else {
                Err(err)
            }
        }
    }
}

fn get_local_packages(build_env: &Build) -> Fallible<Vec<Package>> {
    let output = build_env
        .cargo()
        .args(["metadata", "--no-deps", "--format-version=1"])
        .log_output(false)
        .run_capture()?;
    let output = output.stdout_lines().join("\n");
    parse_local_packages(&output)
}

fn parse_local_packages(s: &str) -> Fallible<Vec<Package>> {
    let metadata = MetadataCommand::parse(s).context("failed to parse `cargo metadata` output")?;
    Ok(metadata.packages)
}

fn run_cargo(
    ctx: &TaskCtx,
    build_env: &Build,
    args: &[&str],
    check_errors: bool,
    local_packages: &[Package],
    env: HashMap<&'static str, String>,
    cap_lints: Option<CapLints>,
) -> Fallible<()> {
    let local_packages_id: HashSet<_> = local_packages.iter().map(|p| &p.id).collect();

    let mut args = args.to_vec();
    if let Some(ref target) = ctx.toolchain.target {
        args.extend(["--target", target]);
    }
    if let Some(ref tc_cargoflags) = ctx.toolchain.cargoflags {
        args.extend(tc_cargoflags.split(' '));
    }

    let mut rustflags = cap_lints
        .map(|cap| format!("--cap-lints={cap}"))
        .unwrap_or_default();
    if let Some(ref tc_rustflags) = ctx.toolchain.rustflags {
        rustflags.push(' ');
        rustflags.push_str(tc_rustflags);
    }

    let mut rustdocflags = cap_lints
        .map(|cap| format!("--cap-lints={cap}"))
        .unwrap_or_default();
    if let Some(ref tc_rustdocflags) = ctx.toolchain.rustdocflags {
        rustdocflags.push(' ');
        rustdocflags.push_str(tc_rustdocflags);
    }

    let mut did_ice = false;
    let mut did_network = false;
    let mut did_trybuild = false;
    let mut ran_out_of_space = false;
    let mut error_codes = BTreeSet::new();
    let mut deps = BTreeSet::new();

    let mut detect_error = |line: &str, actions: &mut ProcessLinesActions| {
        if line.contains("urlopen error") && line.contains("Temporary failure in name resolution") {
            did_network = true;
        }
        if line.contains("Address already in use") {
            did_network = true;
        }
        if line.contains("collect2: fatal error: ld terminated with signal 7 [Bus error]") {
            // the cause of the bus error is running out of disk space
            ran_out_of_space = true;
        }
        if line.to_lowercase().contains("no space left on device") {
            ran_out_of_space = true;
        }
        if line.contains("code: 111") && line.contains("Connection refused") {
            did_network = true;
        }
        if line.contains("the environment variable TRYBUILD=overwrite") {
            did_trybuild = true;
        }

        // Avoid trying to deserialize non JSON output
        if !line.starts_with('{') {
            return;
        }

        let message = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(_) => return,
        };

        match message {
            Message::CompilerMessage(compiler_message) => {
                let inner_message = compiler_message.message;
                match (inner_message.level, &compiler_message.package_id) {
                    // the only local crate in a well defined job is the crate currently being tested
                    (DiagnosticLevel::Error, pkgid) if local_packages_id.contains(pkgid) => {
                        if let Some(code) = inner_message.code {
                            error_codes.insert(DiagnosticCode::from(code.code));
                        }
                    }
                    (DiagnosticLevel::Ice, pkgid) if local_packages_id.contains(pkgid) => {
                        did_ice = true
                    }
                    // If the error is in a crate that is not local then it's referred to a dependency
                    // of the current crate
                    (DiagnosticLevel::Error, pkgid) => {
                        if let Ok(krate) = Crate::try_from(pkgid) {
                            deps.insert(krate);
                        }
                    }
                    (DiagnosticLevel::Ice, pkgid) => {
                        if let Ok(krate) = Crate::try_from(pkgid) {
                            deps.insert(krate);
                        }
                    }
                    _ => (),
                }

                actions.replace_with_lines(inner_message.rendered.unwrap_or_default().split('\n'));
            }
            _ => actions.remove_line(),
        }
    };

    let mut command = build_env
        .cargo()
        .args(&args)
        .env("CARGO_INCREMENTAL", "0")
        .env("RUST_BACKTRACE", "full")
        .env("RUSTFLAGS", rustflags)
        .env("RUSTDOCFLAGS", rustdocflags);
    for (var, data) in env {
        command = command.env(var, data);
    }

    if check_errors {
        command = command.process_lines(&mut detect_error);
    }

    if ctx.quiet {
        command = command.no_output_timeout(None);
    }

    match command.run() {
        Ok(()) => Ok(()),
        e @ Err(_) => {
            if did_ice {
                e.context(FailureReason::ICE)
            } else if ran_out_of_space {
                e.context(FailureReason::NoSpace)
            } else if !deps.is_empty() {
                e.context(FailureReason::DependsOn(deps))
            } else if !error_codes.is_empty() {
                e.context(FailureReason::CompilerError(error_codes))
            } else if did_network {
                e.context(FailureReason::NetworkAccess)
            } else if did_trybuild {
                e.context(FailureReason::CompilerDiagnosticChange)
            } else {
                e.map_err(|err| err.into())
            }
        }
    }
}

/// A cargo message
///
/// This duplicates cargo_metadata::Message, but without variants we don't need to avoid recursion
/// issues. See https://github.com/rust-lang/rust/issues/152354 for context.
#[derive(Debug, Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum Message {
    /// The compiler wants to display a message
    CompilerMessage(CompilerMessage),
    #[serde(other)]
    Other,
}

/// A cargo message
///
/// This duplicates cargo_metadata::CompilerMessage, but without variants we don't need to avoid recursion
/// issues. See https://github.com/rust-lang/rust/issues/152354 for context.
#[derive(Debug, Deserialize)]
struct CompilerMessage {
    /// The package this message belongs to
    package_id: cargo_metadata::PackageId,
    /// The message the compiler sent.
    message: Diagnostic,
}

/// A diagnostic message generated by rustc
///
/// This duplicates cargo_metadata::Diagnostic, but without variants we don't need to avoid recursion
/// issues. See https://github.com/rust-lang/rust/issues/152354 for context.
#[derive(Debug, Deserialize)]
struct Diagnostic {
    /// The associated error code for this diagnostic
    code: Option<cargo_metadata::diagnostic::DiagnosticCode>,
    /// "error: internal compiler error", "error", "warning", "note", "help"
    level: cargo_metadata::diagnostic::DiagnosticLevel,
    /// The message as rustc would render it
    rendered: Option<String>,
}

pub(super) fn run_test(
    action: &str,
    ctx: &TaskCtx,
    test_fn: fn(&TaskCtx, &Build, &[Package]) -> Fallible<TestResult>,
    logs: &LogStorage,
) -> Fallible<TestResult> {
    rustwide::logging::capture(logs, || {
        info!(
            "{} {} against {} for {}",
            action, ctx.krate, ctx.toolchain, ctx.experiment.name
        );
        let sandbox = SandboxBuilder::new()
            .memory_limit(Some(ctx.config.sandbox.memory_limit.to_bytes()))
            .enable_networking(false)
            .source_dir_mount_kind(ctx.mount_kind);

        let krate = &ctx.krate.to_rustwide();
        let mut build_dir = ctx.build_dir.lock().unwrap();
        let mut build = build_dir.build(ctx.toolchain, krate, sandbox);

        for patch in ctx.toolchain.patches.iter() {
            build = build.patch_with_git(&patch.name, patch.repo.as_str(), &patch.branch);
        }

        detect_broken(
            build
                .run(|build| {
                    let local_packages = get_local_packages(build)?;
                    test_fn(ctx, build, &local_packages)
                })
                .map(|v| v.into_inner()),
        )
    })
}

fn build(ctx: &TaskCtx, build_env: &Build, local_packages: &[Package]) -> Fallible<()> {
    run_cargo(
        ctx,
        build_env,
        &["build", "--frozen", "--message-format=json"],
        true,
        local_packages,
        HashMap::default(),
        Some(ctx.experiment.cap_lints),
    )?;
    run_cargo(
        ctx,
        build_env,
        &["test", "--frozen", "--no-run", "--message-format=json"],
        true,
        local_packages,
        HashMap::default(),
        Some(ctx.experiment.cap_lints),
    )?;
    Ok(())
}

fn test(ctx: &TaskCtx, build_env: &Build) -> Fallible<()> {
    run_cargo(
        ctx,
        build_env,
        &["test", "--frozen"],
        false,
        &[],
        HashMap::default(),
        Some(ctx.experiment.cap_lints),
    )
}

pub(super) fn test_build_and_test(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages_id: &[Package],
) -> Fallible<TestResult> {
    let build_r = build(ctx, build_env, local_packages_id);
    let test_r = if build_r.is_ok() {
        Some(test(ctx, build_env))
    } else {
        None
    };

    Ok(match (build_r, test_r) {
        (Err(err), None) => TestResult::BuildFail(failure_reason(&err)),
        (Ok(_), Some(Err(err))) => TestResult::TestFail(failure_reason(&err)),
        (Ok(_), Some(Ok(_))) => TestResult::TestPass,
        (_, _) => unreachable!(),
    })
}

pub(super) fn test_build_only(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages_id: &[Package],
) -> Fallible<TestResult> {
    if let Err(err) = build(ctx, build_env, local_packages_id) {
        Ok(TestResult::BuildFail(failure_reason(&err)))
    } else {
        Ok(TestResult::TestSkipped)
    }
}

pub(super) fn test_check_only(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages_id: &[Package],
) -> Fallible<TestResult> {
    if let Err(err) = run_cargo(
        ctx,
        build_env,
        &[
            "check",
            "--frozen",
            "--all",
            "--all-targets",
            "--message-format=json",
        ],
        true,
        local_packages_id,
        HashMap::default(),
        Some(ctx.experiment.cap_lints),
    ) {
        Ok(TestResult::BuildFail(failure_reason(&err)))
    } else {
        Ok(TestResult::TestPass)
    }
}

pub(super) fn test_clippy_only(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages: &[Package],
) -> Fallible<TestResult> {
    if let Err(err) = run_cargo(
        ctx,
        build_env,
        &[
            "clippy",
            "--frozen",
            "--all",
            "--all-targets",
            "--message-format=json",
        ],
        true,
        local_packages,
        HashMap::default(),
        Some(ctx.experiment.cap_lints),
    ) {
        Ok(TestResult::BuildFail(failure_reason(&err)))
    } else {
        Ok(TestResult::TestPass)
    }
}

pub(super) fn test_rustdoc(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages: &[Package],
) -> Fallible<TestResult> {
    let run = |cargo_args, env| {
        let res = run_cargo(
            ctx,
            build_env,
            cargo_args,
            true,
            local_packages,
            env,
            Some(ctx.experiment.cap_lints),
        );

        // Make sure to remove the built documentation
        // There is no point in storing it after the build is done
        remove_dir_all(build_env.host_target_dir().join("doc"))?;

        res
    };

    // first, run a normal `cargo doc`
    let res = run(
        &[
            "doc",
            "--frozen",
            "--no-deps",
            "--document-private-items",
            "--message-format=json",
        ],
        HashMap::default(),
    );
    if let Err(err) = res {
        return Ok(TestResult::BuildFail(failure_reason(&err)));
    }

    // next, if this is a library, run it with docs.rs metadata applied.
    if local_packages
        .iter()
        .any(|p| p.targets.iter().any(is_library))
    {
        let src = build_env.host_source_dir();
        let metadata = DocsrsMetadata::from_crate_root(src)?;
        let cargo_args = metadata.cargo_args(
            &["--frozen".into(), "--message-format=json".into()],
            &["--document-private-items".into()],
        );
        assert_eq!(cargo_args[0], "rustdoc");
        let cargo_args: Vec<_> = cargo_args.iter().map(|s| s.as_str()).collect();
        let mut env = metadata.environment_variables();
        // docsrs-metadata requires a nightly environment, but crater sometimes runs tests on beta and
        // stable.
        env.insert("RUSTC_BOOTSTRAP", "1".to_string());

        if let Err(err) = run(&cargo_args, env) {
            return Ok(TestResult::BuildFail(failure_reason(&err)));
        }
    }

    Ok(TestResult::TestPass)
}

fn is_library(target: &Target) -> bool {
    // Some examples and tests can be libraries (e.g. if they use `cdylib`).
    target.crate_types.iter().any(|ty| *ty != CrateType::Bin)
        && target
            .kind
            .iter()
            .all(|k| ![TargetKind::Example, TargetKind::Test, TargetKind::Bench].contains(k))
}

pub(crate) fn fix(
    ctx: &TaskCtx,
    build_env: &Build,
    local_packages_id: &[Package],
) -> Fallible<TestResult> {
    if let Err(err) = run_cargo(
        ctx,
        build_env,
        &[
            "fix",
            "--allow-no-vcs",
            "--allow-dirty",
            "--frozen",
            "--all",
            "--all-targets",
            "--message-format=json",
        ],
        true,
        local_packages_id,
        HashMap::default(),
        None,
    ) {
        Ok(TestResult::BuildFail(failure_reason(&err)))
    } else {
        Ok(TestResult::TestPass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_failure_reason() {
        let error: anyhow::Error = anyhow!(CommandError::IO(std::io::Error::other("Test")));
        assert_eq!(failure_reason(&error), FailureReason::Unknown);
        assert_eq!(
            failure_reason(&error.context(FailureReason::ICE)),
            FailureReason::ICE
        );
    }

    /// Taken from cargo's own metadata test suite
    /// <https://github.com/rust-lang/cargo/blob/ae8f06eb41b8c4a534d0f280f1b9d287f45ead73/tests/testsuite/metadata.rs#L12>.
    const MINIMAL_METADATA_V1: &str = r#"{
        "metadata": null,
        "packages": [
            {
                "authors": [
                    "wycats@example.com"
                ],
                "categories": [],
                "default_run": null,
                "dependencies": [],
                "description": null,
                "documentation": null,
                "edition": "2015",
                "features": {},
                "homepage": null,
                "id": "path+[ROOTURL]/foo#0.5.0",
                "keywords": [],
                "license": null,
                "license_file": null,
                "links": null,
                "manifest_path": "[ROOT]/foo/Cargo.toml",
                "metadata": null,
                "name": "foo",
                "publish": null,
                "readme": null,
                "repository": null,
                "rust_version": null,
                "source": null,
                "targets": [
                    {
                        "crate_types": [
                            "bin"
                        ],
                        "doc": true,
                        "doctest": false,
                        "edition": "2015",
                        "kind": [
                            "bin"
                        ],
                        "name": "foo",
                        "src_path": "[ROOT]/foo/src/foo.rs",
                        "test": true
                    }
                ],
                "version": "0.5.0"
            }
        ],
        "resolve": {
            "nodes": [
                {
                    "dependencies": [],
                    "deps": [],
                    "features": [],
                    "id": "path+[ROOTURL]/foo#0.5.0"
                }
            ],
            "root": "path+[ROOTURL]/foo#0.5.0"
        },
        "target_directory": "[ROOT]/foo/target",
        "build_directory": "[ROOT]/foo/target",
        "version": 1,
        "workspace_default_members": [
            "path+[ROOTURL]/foo#0.5.0"
        ],
        "workspace_members": [
            "path+[ROOTURL]/foo#0.5.0"
        ],
        "workspace_root": "[ROOT]/foo"
    }"#;

    #[test]
    fn test_minimal_cargo_metadata() {
        // Naive "expectation" smoke tests on `cargo_metadata` against the minimal metadata test
        // case in cargo's own metadata test suite.
        let packages = parse_local_packages(MINIMAL_METADATA_V1).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name.as_str(), "foo");
        assert!(packages[0].targets.iter().any(|t| t.is_bin()));
    }

    #[test]
    fn test_invalid_cargo_metadata() {
        assert!(parse_local_packages("").is_err());
        assert!(parse_local_packages("warning: not a metadata message").is_err());
        let no_workspace_root = MINIMAL_METADATA_V1.replace(r#"workspace_root"#, "INVALID_KEY");
        assert!(parse_local_packages(&no_workspace_root).is_err());
    }
}
