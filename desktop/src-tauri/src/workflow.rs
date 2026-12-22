use crate::core::{
    backup::managed_backup_root,
    bridge::register_project_with_detected_cli,
    discovery::{
        discover_codex as core_discover_codex, resolve_codex_home, resolve_existing_codex_home,
        DiscoveryContext,
    },
    error::{ErrorCode, RehomeError},
    export_progress::{ExportProgress, ExportStage, Reporter},
    import_progress::{ImportProgress, ImportReporter, ImportStage, ImportStep},
    models::{
        CodexInventory, ContentCounts, CreatePackageReport, CreatePackageRequest,
        FileConflictResolution, PackageMode, PackagePreview, ProjectEntry, RecoveryStatus,
        RegistrationStatus, RestoreOptions, RestorePlan, RestoreReport, RollbackReport, SourceOs,
        TargetInventory, TransactionHistory, TransactionSummary,
    },
    package::{
        create_verified_package_replacing, inspect_package as core_inspect_package,
        inspect_with_progress,
    },
    planner::{
        build_restore_plan_with_progress as core_build_restore_plan, workspace_relative_parts,
        RestorePlanningOptions,
    },
    restore::{
        apply_restore_by_id_with_progress,
        list_transaction_history as core_list_transaction_history, rollback as core_rollback,
        transaction_summary as core_transaction_summary,
    },
};
use crate::support::{self, models::*, SupportService};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf, Prefix},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{AppHandle, State, WebviewWindow};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_opener::OpenerExt;
use uuid::Uuid;

mod export_history;
use export_history::ExportHistory;

const GRANT_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePackageSelection {
    #[serde(default = "include_project_files_by_default")]
    pub include_project_files: bool,
    pub project_ids: Vec<Uuid>,
    pub conversation_ids: Vec<Uuid>,
    pub skill_ids: Vec<Uuid>,
    pub plugin_ids: Vec<Uuid>,
    pub generated_image_ids: Vec<Uuid>,
}

fn include_project_files_by_default() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct DiscoveredInventory {
    #[serde(flatten)]
    pub inventory: CodexInventory,
    pub export_history: ExportHistory,
}

#[derive(Debug, Serialize)]
pub struct CreatedPackage {
    #[serde(flatten)]
    pub report: CreatePackageReport,
    pub archive_hash: String,
    pub reveal_id: Uuid,
    pub export_history: ExportHistory,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectedPackage {
    pub selection_id: Uuid,
    #[serde(flatten)]
    pub preview: PackagePreview,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildRestorePlanRequest {
    SelectDestinations {
        package_selection_id: Uuid,
        #[serde(default)]
        reuse_saved_mappings: bool,
    },
    Build {
        package_selection_id: Uuid,
        destination_selection_id: Uuid,
        conflict_resolution: Option<FileConflictResolution>,
        #[serde(default)]
        copy_conflicting_conversations: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BuildRestorePlanResponse {
    Destinations {
        selection_id: Uuid,
        target_codex_home: PathBuf,
        projects_root: PathBuf,
        backup_root: PathBuf,
        project_destinations: HashMap<Uuid, PathBuf>,
    },
    Plan {
        plan: RestorePlan,
        configuration_differences: Option<Vec<crate::core::configuration::ConfigurationDifference>>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRestoreSelection {
    pub plan_id: Uuid,
    pub codex_closed_confirmed: bool,
    pub register_projects: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RollbackAction {
    Rollback,
    Resume,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackSelection {
    pub transaction_id: Uuid,
    pub action: RollbackAction,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenPathSelection {
    Granted { object_id: Uuid },
    Transaction { path: PathBuf, transaction_id: Uuid },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRestoredThreadSelection {
    pub path: PathBuf,
    pub transaction_id: Uuid,
}

#[derive(Clone, Default)]
pub struct WorkflowState {
    inner: Arc<Mutex<WorkflowGrants>>,
    support: SupportService,
}

#[derive(Default)]
struct WorkflowGrants {
    packages: HashMap<Uuid, Timed<PackageGrant>>,
    // Only the current import needs its manifest. Never retain staged session files here.
    selected_import: Option<(Uuid, Arc<PackagePreview>)>,
    reveal_paths: HashMap<Uuid, Timed<PathBuf>>,
    restore_locations: HashMap<Uuid, Timed<RestoreLocationGrant>>,
    plans: HashMap<Uuid, Timed<RestorePlanGrant>>,
    rollbacks_in_flight: HashSet<Uuid>,
}

struct Timed<T> {
    value: T,
    expires_at: Instant,
}

#[derive(Clone)]
pub(crate) struct RestoreLocationGrant {
    package_selection_id: Uuid,
    projects_root: PathBuf,
    backup_root: PathBuf,
    project_destinations: HashMap<Uuid, PathBuf>,
}

#[derive(Clone)]
struct PackageGrant {
    path: PathBuf,
    archive_hash: String,
    file_identity: String,
}

struct RestorePlanGrant {
    mode: PackageMode,
    backup_root: PathBuf,
    state: GrantState,
    package_facts: Option<(SourceOs, u32, ContentCounts)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrantState {
    Available,
    InFlight,
}

pub(crate) struct PlanClaim {
    workflow: WorkflowState,
    plan_id: Uuid,
    pub(crate) backup_root: PathBuf,
    mode: PackageMode,
    finished: bool,
    package_facts: Option<(SourceOs, u32, ContentCounts)>,
}

impl PlanClaim {
    pub(crate) fn restore_available(mut self) {
        self.workflow.finish_plan(self.plan_id, true);
        self.finished = true;
    }
}

impl Drop for PlanClaim {
    fn drop(&mut self) {
        if !self.finished {
            self.workflow.finish_plan(self.plan_id, false);
        }
    }
}

pub(crate) struct RollbackClaim {
    workflow: WorkflowState,
    transaction_id: Uuid,
}

impl Drop for RollbackClaim {
    fn drop(&mut self) {
        self.workflow
            .grants()
            .rollbacks_in_flight
            .remove(&self.transaction_id);
    }
}

impl WorkflowState {
    fn grant_reveal_path(&self, path: PathBuf) -> Uuid {
        let id = Uuid::new_v4();
        self.grants().reveal_paths.insert(id, timed(path));
        id
    }

    fn resolve_granted_path(&self, id: Uuid) -> Result<PathBuf, RehomeError> {
        let mut grants = self.grants();
        grants.prune();
        if let Some(grant) = grants.packages.get(&id) {
            validate_package_file_identity(&grant.value)?;
            return Ok(grant.value.path.clone());
        }
        let granted = grants.reveal_paths.get(&id).ok_or_else(|| {
            selection_failed(
                ErrorCode::RestoreFailed,
                "file location permission expired or was not found",
            )
        })?;
        let canonical = canonical_existing_file(&granted.value)?;
        if canonical != granted.value {
            return Err(open_failed("granted file path changed"));
        }
        Ok(canonical)
    }

    pub(crate) fn grant_inspected_package(
        &self,
        path: PathBuf,
        archive_hash: String,
    ) -> Result<Uuid, RehomeError> {
        let file_identity = package_file_identity(&path)?;
        let id = Uuid::new_v4();
        self.grants().packages.insert(
            id,
            timed(PackageGrant {
                path,
                archive_hash,
                file_identity,
            }),
        );
        Ok(id)
    }

    fn select_import(&self, preview: &PackagePreview) -> Result<Uuid, RehomeError> {
        let id = self
            .grant_inspected_package(preview.package_path.clone(), preview.archive_hash.clone())?;
        self.grants().selected_import = Some((id, Arc::new(preview.clone())));
        Ok(id)
    }

    pub(crate) fn resolve_package(&self, id: Uuid) -> Result<Arc<PackagePreview>, RehomeError> {
        let preview = self
            .grants()
            .selected_import
            .as_ref()
            .filter(|(selected, _)| *selected == id)
            .map(|(_, preview)| Arc::clone(preview))
            .ok_or_else(|| {
                selection_failed(
                    ErrorCode::PackageInvalid,
                    "package selection expired or was not found",
                )
            })?;
        self.validate_package_grant(id, &preview.archive_hash)?;
        Ok(preview)
    }

    pub(crate) fn validate_package_grant(
        &self,
        id: Uuid,
        archive_hash: &str,
    ) -> Result<PathBuf, RehomeError> {
        let mut grants = self.grants();
        grants.prune();
        let grant = grants.packages.get(&id).ok_or_else(|| {
            selection_failed(
                ErrorCode::PackageInvalid,
                "package selection expired or was not found",
            )
        })?;
        validate_package_file_identity(&grant.value)?;
        if !grant.value.archive_hash.eq_ignore_ascii_case(archive_hash) {
            return Err(selection_failed(
                ErrorCode::PackageInvalid,
                "selected package archive hash changed after inspection",
            ));
        }
        Ok(grant.value.path.clone())
    }

    pub(crate) fn grant_restore_locations(
        &self,
        package_selection_id: Uuid,
        projects_root: PathBuf,
        backup_root: PathBuf,
        project_destinations: HashMap<Uuid, PathBuf>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        self.grants().restore_locations.insert(
            id,
            timed(RestoreLocationGrant {
                package_selection_id,
                projects_root,
                backup_root,
                project_destinations,
            }),
        );
        id
    }

    pub(crate) fn resolve_restore_locations(
        &self,
        package_selection_id: Uuid,
        id: Uuid,
    ) -> Result<RestoreLocationGrant, RehomeError> {
        let mut grants = self.grants();
        grants.prune();
        let grant = grants.restore_locations.get(&id).ok_or_else(|| {
            selection_failed(
                ErrorCode::RestoreFailed,
                "restore location selection expired or was not found",
            )
        })?;
        if grant.value.package_selection_id != package_selection_id {
            return Err(selection_failed(
                ErrorCode::RestoreFailed,
                "restore locations do not belong to the selected package",
            ));
        }
        Ok(grant.value.clone())
    }

    pub(crate) fn grant_plan(
        &self,
        plan_id: Uuid,
        backup_root: PathBuf,
    ) -> Result<(), RehomeError> {
        let mut grants = self.grants();
        grants.prune();
        if grants
            .plans
            .get(&plan_id)
            .is_some_and(|grant| grant.value.state == GrantState::InFlight)
        {
            return Err(selection_failed(
                ErrorCode::RestoreFailed,
                "restore plan is already being applied",
            ));
        }
        grants.plans.insert(
            plan_id,
            timed(RestorePlanGrant {
                mode: PackageMode::Full,
                backup_root,
                state: GrantState::Available,
                package_facts: None,
            }),
        );
        Ok(())
    }

    pub(crate) fn claim_plan(&self, plan_id: Uuid) -> Result<PlanClaim, RehomeError> {
        let mut grants = self.grants();
        grants.prune();
        let grant = grants.plans.get_mut(&plan_id).ok_or_else(|| {
            selection_failed(
                ErrorCode::RestoreFailed,
                "restore plan capability expired or was not found",
            )
        })?;
        if grant.value.state != GrantState::Available {
            return Err(selection_failed(
                ErrorCode::RestoreFailed,
                "restore plan is already being applied",
            ));
        }
        grant.value.state = GrantState::InFlight;
        Ok(PlanClaim {
            workflow: self.clone(),
            plan_id,
            backup_root: grant.value.backup_root.clone(),
            mode: grant.value.mode,
            finished: false,
            package_facts: grant.value.package_facts.clone(),
        })
    }

    fn finish_plan(&self, plan_id: Uuid, restore_available: bool) {
        let mut grants = self.grants();
        if restore_available {
            if let Some(grant) = grants.plans.get_mut(&plan_id) {
                if grant.value.state == GrantState::InFlight {
                    grant.value.state = GrantState::Available;
                    grant.expires_at = Instant::now() + GRANT_TTL;
                }
            }
        } else {
            grants.plans.remove(&plan_id);
        }
    }

    pub(crate) fn claim_rollback(
        &self,
        transaction_id: Uuid,
    ) -> Result<RollbackClaim, RehomeError> {
        let mut grants = self.grants();
        if !grants.rollbacks_in_flight.insert(transaction_id) {
            return Err(selection_failed(
                ErrorCode::RollbackFailed,
                "transaction rollback is already in progress",
            ));
        }
        Ok(RollbackClaim {
            workflow: self.clone(),
            transaction_id,
        })
    }

    fn grants(&self) -> std::sync::MutexGuard<'_, WorkflowGrants> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl WorkflowGrants {
    fn prune(&mut self) {
        let now = Instant::now();
        self.packages.retain(|_, grant| grant.expires_at > now);
        if self
            .selected_import
            .as_ref()
            .is_some_and(|(id, _)| !self.packages.contains_key(id))
        {
            self.selected_import = None;
        }
        self.reveal_paths.retain(|_, grant| grant.expires_at > now);
        self.restore_locations
            .retain(|_, grant| grant.expires_at > now);
        self.plans
            .retain(|_, grant| grant.value.state == GrantState::InFlight || grant.expires_at > now);
    }
}

fn timed<T>(value: T) -> Timed<T> {
    Timed {
        value,
        expires_at: Instant::now() + GRANT_TTL,
    }
}

#[tauri::command]
pub async fn discover_codex(
    state: State<'_, WorkflowState>,
) -> Result<DiscoveredInventory, RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::CodexNotFound, move || {
        let mut inventory = core_discover_codex(None)?;
        for image in &mut inventory.generated_images {
            let canonical = canonical_existing_file(&image.source_path)?;
            image.reveal_id = Some(state.grant_reveal_path(canonical));
        }
        Ok(DiscoveredInventory {
            export_history: export_history::read(&inventory).into(),
            inventory,
        })
    })
    .await
}

#[tauri::command]
pub async fn create_package(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, WorkflowState>,
    selection: CreatePackageSelection,
    on_progress: tauri::ipc::Channel<ExportProgress>,
) -> Result<Option<CreatedPackage>, SupportFailure> {
    let state = state.inner().clone();
    run_supported(Stage::Export, state.support.clone(), move |snapshot| {
        // Losing the window must not abort or invalidate an export in progress.
        let mut notify = |event| {
            let _ = on_progress.send(event);
        };
        let mut progress = Reporter::new(&mut notify);
        // Check before asking for a filename. The user can quit Codex without
        // losing the selection or approving replacement of an existing file.
        if !selection.include_project_files {
            let home = resolve_codex_home(None, &DiscoveryContext::from_process_environment())?;
            snapshot.codex_home = Some(home.clone());
            ensure_session_export_idle(&home)?;
        }
        progress.begin(ExportStage::Choosing, 0);
        let Some(selected) = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("保存 ReHome 包")
            .set_file_name(format!(
                "handoff-{}.rehome",
                chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")
            ))
            .add_filter("ReHome 包", &["rehome"])
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let output_path = canonical_save_path(selected)?;
        progress.begin(ExportStage::Scanning, 0);
        snapshot.package_path = Some(output_path.clone());
        let inventory = core_discover_codex(None)?;
        snapshot.codex_home = Some(inventory.codex_home.clone());
        snapshot.source_os = Some(inventory.source_os);
        let references = if !selection.include_project_files {
            // A new session may have opened while the save sheet was up.
            ensure_session_export_idle(&inventory.codex_home)?;
            Some(selected_project_references(&inventory, &selection)?)
        } else {
            None
        };
        let request = resolve_create_package_request(&inventory, selection, output_path)?;
        // The native save dialog only returns an existing filename after the user confirms replace.
        let (report, preview) =
            create_verified_package_replacing(request, references.as_deref(), &mut progress)?;
        progress.begin(ExportStage::Finishing, 0);
        let canonical = canonical_existing_file(&report.package_path)?;
        let reveal_id = state.grant_inspected_package(canonical, preview.archive_hash.clone())?;
        // Only the validated contents count. A failed ledger write must not
        // turn a usable package into an apparent export failure.
        let export_history = export_history::record(&inventory, &preview).into();
        Ok(Some(CreatedPackage {
            report,
            archive_hash: preview.archive_hash,
            reveal_id,
            export_history,
        }))
    })
    .await
}

#[tauri::command]
pub async fn remember_export_package(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Option<ExportHistory>, RehomeError> {
    run_blocking(ErrorCode::PackageInvalid, move || {
        let Some(selected) = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("选择本机已导出的迁移包，仅补录导出记录")
            .add_filter("ReHome 包", &["rehome"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        let path = canonical_existing_file(&selected_path(selected)?)?;
        if !has_rehome_extension(&path) {
            return Err(selection_failed(
                ErrorCode::PackageInvalid,
                "selected package must use the .rehome extension",
            ));
        }
        let preview = core_inspect_package(&path)?;
        if preview.manifest.conversations.is_empty() {
            return Err(selection_failed(
                ErrorCode::PackageInvalid,
                "这个迁移包不含对话。",
            ));
        }
        let inventory = core_discover_codex(None)?;
        let ids = export_history::record(&inventory, &preview)?;
        Ok(Some(ExportHistory::from(Ok(ids))))
    })
    .await
}

#[tauri::command]
pub async fn inspect_package(
    on_progress: tauri::ipc::Channel<ImportProgress>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, WorkflowState>,
) -> Result<Option<InspectedPackage>, SupportFailure> {
    let state = state.inner().clone();
    run_supported(Stage::Inspect, state.support.clone(), move |snapshot| {
        let Some(selected) = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("选择 ReHome 包")
            .add_filter("ReHome 包", &["rehome"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        let path = canonical_existing_file(&selected_path(selected)?)?;
        snapshot.package_path = Some(path.clone());
        if !has_rehome_extension(&path) {
            return Err(selection_failed(
                ErrorCode::PackageInvalid,
                "selected package must use the .rehome extension",
            ));
        }
        let mut send = |event| {
            let _ = on_progress.send(event);
        };
        let mut progress = ImportReporter::new(&mut send);
        let preview = inspect_with_progress(&path, &mut progress)?.preview;
        support::capture_package(snapshot, &preview);
        let selection_id = state.select_import(&preview)?;
        Ok(Some(InspectedPackage {
            selection_id,
            preview,
        }))
    })
    .await
}

#[tauri::command]
pub async fn build_restore_plan(
    on_progress: tauri::ipc::Channel<ImportProgress>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, WorkflowState>,
    request: BuildRestorePlanRequest,
) -> Result<Option<BuildRestorePlanResponse>, SupportFailure> {
    let state = state.inner().clone();
    run_supported(Stage::Plan, state.support.clone(), move |snapshot| {
        let mut send = |event| {
            let _ = on_progress.send(event);
        };
        let mut progress = ImportReporter::new(&mut send);
        match request {
            BuildRestorePlanRequest::SelectDestinations {
                package_selection_id,
                reuse_saved_mappings,
            } => {
                snapshot.stage = Stage::Destinations;
                progress.step(ImportStep::Mapping);
                // Path selection needs only verified project metadata, not a second full
                // archive scan or an inventory of every local conversation.
                let package = state.resolve_package(package_selection_id)?;
                support::capture_package(snapshot, &package);
                let requested =
                    resolve_codex_home(None, &DiscoveryContext::from_process_environment())?;
                let (codex_home, _) = resolve_existing_codex_home(&requested)?;
                snapshot.codex_home = Some(codex_home.clone());
                let session_only = package.manifest.mode == PackageMode::SessionsOnly;
                let backup_root = managed_backup_root()?;
                let project_destinations = if session_only {
                    let mapping_file =
                        crate::core::backup::app_data_root_path()?.join(MAPPING_FILE);
                    let Some(paths) =
                        select_project_folders(
                            &mapping_file,
                            &package.manifest.projects,
                            mapping_namespace(
                                package.manifest.source_device_id,
                                package.manifest.package_id,
                            ),
                            &codex_home,
                            &backup_root,
                            reuse_saved_mappings,
                            |project, previous| {
                                progress.begin(ImportStage::ChoosingFolder, 0);
                                let mut dialog = app.dialog().file().set_parent(&window).set_title(
                                    format!("为「{}」选择本机已有的项目目录", project.name),
                                );
                                if let Some(path) = previous {
                                    dialog = dialog.set_directory(path);
                                }
                                dialog.blocking_pick_folder().map(selected_path).transpose()
                            },
                        )?
                    else {
                        return Ok(None);
                    };
                    paths
                } else {
                    HashMap::new()
                };
                let projects_root = if session_only || package.manifest.projects.is_empty() {
                    default_unused_projects_root(&codex_home)?
                } else {
                    progress.begin(ImportStage::ChoosingFolder, 0);
                    let Some(projects) = app
                        .dialog()
                        .file()
                        .set_parent(&window)
                        .set_title("选择项目目录")
                        .blocking_pick_folder()
                    else {
                        return Ok(None);
                    };
                    canonical_existing_directory(&selected_path(projects)?)?
                };
                validate_restore_location_separation(&projects_root, &backup_root)?;
                let selection_id = state.grant_restore_locations(
                    package_selection_id,
                    projects_root.clone(),
                    backup_root.clone(),
                    project_destinations.clone(),
                );
                Ok(Some(BuildRestorePlanResponse::Destinations {
                    selection_id,
                    target_codex_home: codex_home,
                    projects_root,
                    backup_root,
                    project_destinations,
                }))
            }
            BuildRestorePlanRequest::Build {
                package_selection_id,
                destination_selection_id,
                conflict_resolution,
                copy_conflicting_conversations,
            } => {
                // The planner independently verifies the archive against this exact preview.
                // Resolve both grants before starting work that may take longer than their TTL.
                let package = state.resolve_package(package_selection_id)?;
                progress.step(ImportStep::Preview);
                let RestoreLocationGrant {
                    projects_root,
                    backup_root,
                    project_destinations,
                    ..
                } = state
                    .resolve_restore_locations(package_selection_id, destination_selection_id)?;
                support::capture_package(snapshot, &package);
                let inventory = crate::core::discovery::discover_for_import(&mut progress)?;
                snapshot.codex_home = Some(inventory.codex_home.clone());
                let configuration_differences =
                    package
                        .manifest
                        .source_configuration
                        .as_ref()
                        .map(|source| {
                            source.differences_from(
                                &crate::core::configuration::ConfigurationSummary::read(&inventory),
                            )
                        });
                let options = RestorePlanningOptions {
                    project_destinations,
                    defer_conflicting_conversations: package.manifest.mode
                        == PackageMode::SessionsOnly
                        && !copy_conflicting_conversations,
                };
                let target = TargetInventory {
                    codex_home: inventory.codex_home,
                    target_os: inventory.source_os,
                    target_arch: inventory.source_arch,
                    counts: inventory.counts,
                    projects: inventory.projects,
                    conversations: inventory.conversations,
                };
                let plan = core_build_restore_plan(
                    &package,
                    &target,
                    &projects_root,
                    conflict_resolution,
                    &options,
                    &mut progress,
                )?;
                state.grant_plan(plan.plan_id, backup_root)?;
                if let Some(grant) = state.grants().plans.get_mut(&plan.plan_id) {
                    grant.value.mode = package.manifest.mode;
                    grant.value.package_facts = Some((
                        package.manifest.source_os,
                        package.manifest.schema_version,
                        package.manifest.counts.clone(),
                    ));
                }
                Ok(Some(BuildRestorePlanResponse::Plan {
                    plan,
                    configuration_differences,
                }))
            }
        }
    })
    .await
}

const MAPPING_FILE: &str = "session-project-mappings.json";

fn mapping_namespace(device: Uuid, package: Uuid) -> Uuid {
    // 旧包的设备标识可能全是零。只复用同一个包的选择，避免不同来源的同名路径串用。
    if device.is_nil() {
        Uuid::new_v5(&package, b"codex-rehome/package-mappings")
    } else {
        device
    }
}

fn mapping_error(error: impl std::fmt::Display) -> RehomeError {
    selection_failed(
        ErrorCode::RestoreFailed,
        format!("无法读取或保存项目目录映射。{error}"),
    )
}

fn read_mapping_file(path: &Path) -> Result<Option<Vec<u8>>, RehomeError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read(path).map(Some).map_err(mapping_error),
        Ok(_) => Err(mapping_error("mapping file must be a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(mapping_error(error)),
    }
}

fn save_project_mappings(
    path: &Path,
    original: Option<&[u8]>,
    invalid: bool,
    saved: &HashMap<String, PathBuf>,
) -> Result<(), RehomeError> {
    let parent = path
        .parent()
        .ok_or_else(|| mapping_error("missing mapping directory"))?;
    let directory = crate::core::stable_fs::PinnedParent::open(parent).map_err(mapping_error)?;
    let name = OsStr::new(MAPPING_FILE);
    let bytes = serde_json::to_vec(saved).map_err(mapping_error)?;
    // 文件夹选择可能耗时很久，不能覆盖期间由其他实例保存的选择。
    if read_mapping_file(path)?.as_deref() != original {
        return Err(mapping_error("目录映射已变化，请重新选择"));
    }
    if invalid {
        let backup = format!("session-project-mappings.invalid-{}.json", Uuid::new_v4());
        directory
            .rename_child_if_absent(name, OsStr::new(&backup))
            .map_err(mapping_error)?;
        if read_mapping_file(&parent.join(&backup))?.as_deref() != original {
            directory
                .rename_child_if_absent(OsStr::new(&backup), name)
                .map_err(mapping_error)?;
            return Err(mapping_error("目录映射已变化，请重新选择"));
        }
    }
    if invalid || original.is_none() {
        // 备份后若已有其他实例新建映射，保留它和原备份，避免静默覆盖。
        let temporary = format!(".session-project-mappings-{}.tmp", Uuid::new_v4());
        let temporary = OsStr::new(&temporary);
        directory
            .replace_bytes(temporary, &bytes)
            .map_err(mapping_error)?;
        if let Err(error) = directory.rename_child_if_absent(temporary, name) {
            let _ = directory.remove_file(temporary);
            return Err(mapping_error(error));
        }
    } else {
        directory
            .replace_bytes(name, &bytes)
            .map_err(mapping_error)?;
    }
    directory.sync().map_err(mapping_error)
}

/// 静默预览只返回有效映射。补选目录时复用其余映射，全部匹配后仍可手动重选。
fn select_project_folders(
    mapping_file: &Path,
    projects: &[ProjectEntry],
    namespace: Uuid,
    codex_home: &Path,
    backup_root: &Path,
    preview: bool,
    mut pick: impl FnMut(&ProjectEntry, Option<&Path>) -> Result<Option<PathBuf>, RehomeError>,
) -> Result<Option<HashMap<Uuid, PathBuf>>, RehomeError> {
    if projects.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let original = read_mapping_file(mapping_file)?;
    let (mut saved, invalid) = match original.as_deref() {
        Some(bytes) => match serde_json::from_slice::<HashMap<String, PathBuf>>(bytes) {
            Ok(saved) => (saved, false),
            Err(_) => (HashMap::new(), true),
        },
        None => (HashMap::new(), false),
    };
    let mut paths = HashMap::new();
    let mut keys = HashMap::new();
    for project in projects {
        let bytes = serde_json::to_vec(&(
            namespace,
            project.project_id,
            &project.source_path,
            codex_home,
        ))
        .map_err(mapping_error)?;
        let key = format!("{:x}", Sha256::digest(bytes));
        if let Some(path) = saved.get(&key).filter(|path| {
            canonical_existing_directory(path).as_ref().ok() == Some(*path)
                && validate_restore_location_separation(path, backup_root).is_ok()
                && validate_restore_location_separation(path, codex_home).is_ok()
        }) {
            paths.insert(project.project_id, path.clone());
        }
        keys.insert(project.project_id, key);
    }
    if preview {
        return Ok((!paths.is_empty()).then_some(paths));
    }
    let fill_missing = paths.len() < projects.len();
    for project in projects {
        let previous = paths.get(&project.project_id);
        if fill_missing && previous.is_some() {
            continue;
        }
        let Some(selected) = pick(project, previous.map(PathBuf::as_path))? else {
            return Ok(None);
        };
        let path = canonical_existing_directory(&selected)?;
        validate_restore_location_separation(&path, backup_root)?;
        if path.starts_with(codex_home) || codex_home.starts_with(&path) {
            return Err(mapping_error("项目目录和 Codex 数据目录不能互相包含"));
        }
        saved.insert(keys[&project.project_id].clone(), path.clone());
        paths.insert(project.project_id, path);
    }
    save_project_mappings(mapping_file, original.as_deref(), invalid, &saved)?;
    Ok(Some(paths))
}

#[tauri::command]
pub async fn apply_restore(
    on_progress: tauri::ipc::Channel<ImportProgress>,
    state: State<'_, WorkflowState>,
    selection: ApplyRestoreSelection,
) -> Result<RestoreReport, SupportFailure> {
    let state = state.inner().clone();
    run_supported(Stage::Apply, state.support.clone(), move |snapshot| {
        let mut send = |event| {
            let _ = on_progress.send(event);
        };
        let mut progress = ImportReporter::new(&mut send);
        progress.step(ImportStep::Preparing);
        progress.begin(ImportStage::CheckingTarget, 0);
        let plan = crate::core::plan_store::load(selection.plan_id)?;
        // The server owns both the package mode and the targets. Never infer them
        // from the webview's register_projects flag.
        let claim = state.claim_plan(selection.plan_id)?;
        if let Err(error) = ensure_restore_idle(&plan, claim.mode) {
            // No writes yet. Give the user a fresh retry window even if the
            // preview was near expiry when they first clicked Import.
            claim.restore_available();
            return Err(error);
        }
        if let Some((source_os, schema, counts)) = &claim.package_facts {
            snapshot.source_os = Some(*source_os);
            snapshot.package_schema = Some(*schema);
            snapshot.counts = Some(counts.clone());
        }
        support::capture_plan(snapshot, &plan);
        let result = apply_restore_by_id_with_progress(
            selection.plan_id,
            RestoreOptions {
                codex_closed_confirmed: selection.codex_closed_confirmed,
                backup_root: claim.backup_root.clone(),
                register_projects: selection.register_projects,
            },
            |id, status| {
                snapshot.transaction_id = Some(id);
                snapshot.transaction_status = Some(status);
            },
            || ensure_restore_idle(&plan, claim.mode),
            &mut progress,
        );
        if let Ok(report) = &result {
            snapshot.verification_at_import = Some(report.verification.clone());
            if !report.verification.app_registration_valid && !report.registrations.is_empty() {
                snapshot.error_code = Some(ErrorCode::RegistrationIncomplete);
            }
        }
        match result {
            Err(error) if error.code == ErrorCode::CodexRunning => {
                claim.restore_available();
                Err(error)
            }
            result => result,
        }
    })
    .await
}

async fn run_supported<T, F>(
    stage: Stage,
    service: SupportService,
    operation: F,
) -> Result<T, SupportFailure>
where
    T: Send + 'static,
    F: FnOnce(&mut SupportSnapshot) -> Result<T, RehomeError> + Send + 'static,
{
    let fallback = SupportSnapshot::new(stage);
    let result = run_blocking(ErrorCode::RestoreFailed, move || {
        let mut snapshot = SupportSnapshot::new(stage);
        let result = operation(&mut snapshot);
        Ok((result, snapshot))
    })
    .await;
    let (result, mut snapshot) = match result {
        Ok(pair) => pair,
        Err(error) => (Err(error), fallback),
    };
    if let Err(error) = &result {
        snapshot.record_error(error);
    }
    let snapshot = service.refresh(snapshot);
    let id = snapshot.support_id;
    if result.is_err() || snapshot.transaction_id.is_some() {
        service.record(snapshot);
    }
    result.map_err(|error| SupportFailure {
        error,
        support_id: id,
    })
}

#[tauri::command]
pub async fn prepare_support(
    state: State<'_, WorkflowState>,
    selection: PrepareSelection,
) -> Result<SupportPreview, RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RestoreFailed, move || {
        let mut snapshot = match selection.source {
            SupportSource::Incident { support_id } => state.support.incident(support_id)?,
            SupportSource::Transaction { transaction_id } => state
                .support
                .transaction(&open_transaction_by_id(transaction_id)?),
        };
        snapshot = state.support.refresh(snapshot);
        snapshot.user_confirmed_failure = selection.failure_confirmed;
        if let Some(note) = selection.user_note {
            snapshot.user_note = Some(support::render::private_excerpt(
                &support::render::truncate(&note, 2048),
            ));
        }
        state.support.record(snapshot.clone());
        let (mut preview, path) = state.support.preview(&snapshot, selection.locale);
        preview.reveal_id = path
            .and_then(|p| fs::canonicalize(p).ok())
            .map(|p| state.grant_reveal_path(p));
        Ok(preview)
    })
    .await
}

#[tauri::command]
pub async fn copy_support_text(
    app: AppHandle,
    state: State<'_, WorkflowState>,
    selection: CopySelection,
) -> Result<(), RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RestoreFailed, move || {
        let snapshot = state.support.incident(selection.support_id)?;
        if matches!(selection.kind, TextKind::Codex) && !snapshot.can_handoff() {
            return Err(open_failed(
                "confirm the original chat still fails before requesting Codex repair",
            ));
        }
        let (preview, _) = state.support.preview(&snapshot, selection.locale);
        let text = match selection.kind {
            TextKind::Codex => preview.codex_text,
            TextKind::Github => preview.github_text,
        };
        app.clipboard()
            .write_text(text)
            .map_err(|_| open_failed("clipboard unavailable; select and copy the preview text"))
    })
    .await
}

#[tauri::command]
pub async fn open_support_issue(
    app: AppHandle,
    state: State<'_, WorkflowState>,
    selection: IssueSelection,
) -> Result<IssueOpenResult, RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RestoreFailed, move || {
        let snapshot = state.support.incident(selection.support_id)?;
        let url = support::render::issue_url(&snapshot, selection.locale);
        app.opener()
            .open_url(
                url.as_deref().unwrap_or(support::render::ISSUE_URL),
                None::<&str>,
            )
            .map_err(|_| {
                open_failed("browser unavailable; copy the public summary and open GitHub manually")
            })?;
        Ok(if url.is_some() {
            IssueOpenResult::Opened
        } else {
            IssueOpenResult::CopyRequired
        })
    })
    .await
}

#[tauri::command]
pub async fn recheck_support(
    state: State<'_, WorkflowState>,
    selection: RecheckSelection,
) -> Result<RecheckReport, RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RestoreFailed, move || {
        let snapshot = state
            .support
            .refresh(state.support.incident(selection.support_id)?);
        Ok(support::recheck::run(&snapshot))
    })
    .await
}

#[tauri::command]
pub async fn list_transactions() -> Result<TransactionHistory, RehomeError> {
    run_blocking(ErrorCode::RollbackFailed, core_list_transaction_history).await
}

#[tauri::command]
pub async fn rollback_transaction(
    state: State<'_, WorkflowState>,
    selection: RollbackSelection,
) -> Result<RollbackReport, RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RollbackFailed, move || {
        let _claim = state.claim_rollback(selection.transaction_id)?;
        let transaction = rollback_transaction_by_id(selection.transaction_id)?;
        ensure_codex_desktop_is_closed(&transaction.target_codex_home)?;
        validate_rollback_action(transaction.status, selection.action)?;
        core_rollback(selection.transaction_id)
    })
    .await
}

#[tauri::command]
pub async fn open_path(
    app: AppHandle,
    state: State<'_, WorkflowState>,
    selection: OpenPathSelection,
) -> Result<(), RehomeError> {
    let state = state.inner().clone();
    run_blocking(ErrorCode::RestoreFailed, move || {
        let canonical = match selection {
            OpenPathSelection::Granted { object_id } => {
                let granted = state.resolve_granted_path(object_id)?;
                let canonical = canonical_existing(&granted)?;
                if canonical != granted {
                    return Err(open_failed("granted package path changed"));
                }
                canonical
            }
            OpenPathSelection::Transaction {
                path,
                transaction_id,
            } => authorize_open_path(&path, transaction_id, false)?,
        };
        app.opener()
            .reveal_item_in_dir(canonical)
            .map_err(|error| open_failed(format!("could not reveal path: {error}")))
    })
    .await
}

#[tauri::command]
pub async fn open_restored_thread(
    selection: OpenRestoredThreadSelection,
) -> Result<RegistrationStatus, RehomeError> {
    run_blocking(ErrorCode::RegistrationIncomplete, move || {
        let canonical = authorize_open_path(&selection.path, selection.transaction_id, true)?;
        Ok(register_project_with_detected_cli(
            current_source_os(),
            &canonical,
        ))
    })
    .await
}

fn referenced_workspace_ids<'a>(
    projects: &'a [ProjectEntry],
    roots: &'a [serde_json::Value],
) -> impl Iterator<Item = Uuid> + 'a {
    projects.iter().filter_map(move |project| {
        // Windows 的 canonicalize 可能加上 \\?\ 前缀，SQLite 仍保存普通路径。
        // 只匹配同一根目录，不能把其下碰巧存在的嵌套项目也加入导出。
        roots
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|root| {
                workspace_relative_parts(&project.source_path, root)
                    .is_some_and(|suffix| suffix.is_empty())
            })
            .then_some(project.project_id)
    })
}

fn selected_project_references(
    inventory: &CodexInventory,
    selection: &CreatePackageSelection,
) -> Result<Vec<ProjectEntry>, RehomeError> {
    let conversation_ids: HashSet<_> = selection.conversation_ids.iter().copied().collect();
    let mut project_ids: HashSet<_> = inventory
        .conversations
        .iter()
        .filter(|conversation| conversation_ids.contains(&conversation.task_id))
        .filter_map(|conversation| conversation.project_id)
        .collect();
    // A logical project can own several workspaces; map every referenced root.
    if let Some(database) = inventory.state_db_path.as_deref() {
        let current = crate::core::projects::current_threads(database)?;
        for (_, row) in current
            .iter()
            .filter(|(id, _)| conversation_ids.contains(id))
        {
            if let Some(roots) = row
                .get(crate::core::projects::DESCRIPTOR)
                .and_then(|project| project.get("workspace_roots"))
                .and_then(serde_json::Value::as_array)
            {
                project_ids.extend(referenced_workspace_ids(&inventory.projects, roots));
            }
        }
    }
    Ok(inventory
        .projects
        .iter()
        .filter(|project| project_ids.contains(&project.project_id))
        .cloned()
        .collect())
}

pub(crate) fn resolve_create_package_request(
    inventory: &CodexInventory,
    selection: CreatePackageSelection,
    output_path: PathBuf,
) -> Result<CreatePackageRequest, RehomeError> {
    if !selection.include_project_files
        && (!selection.skill_ids.is_empty()
            || !selection.plugin_ids.is_empty()
            || !selection.generated_image_ids.is_empty())
    {
        return Err(selection_failed(
            ErrorCode::ProjectConflict,
            "session-only export cannot include Skills, plugins, or generated files",
        ));
    }
    let selected_projects = selection
        .project_ids
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    if selected_projects.len() != selection.project_ids.len() {
        return Err(selection_failed(
            ErrorCode::ProjectConflict,
            "project selection contains duplicates",
        ));
    }
    let projects_by_id = inventory
        .projects
        .iter()
        .map(|project| (project.project_id, project))
        .collect::<HashMap<_, _>>();
    let project_paths = selection
        .project_ids
        .iter()
        .map(|project_id| {
            projects_by_id
                .get(project_id)
                .and_then(|project| {
                    (project.source_available || !selection.include_project_files)
                        .then(|| PathBuf::from(&project.source_path))
                })
                .ok_or_else(|| {
                    selection_failed(
                        ErrorCode::ProjectConflict,
                        format!(
                            "selected project {project_id} is missing or is not available in fresh discovery; rescan and select its conversations instead"
                        ),
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let project_paths = if selection.include_project_files {
        project_paths
    } else {
        Vec::new()
    };

    let conversations_by_id = inventory
        .conversations
        .iter()
        .map(|conversation| (conversation.task_id, conversation))
        .collect::<HashMap<_, _>>();
    let mut seen_conversations = HashSet::new();
    for conversation_id in &selection.conversation_ids {
        if !seen_conversations.insert(*conversation_id) {
            return Err(selection_failed(
                ErrorCode::ProjectConflict,
                "conversation selection contains duplicates",
            ));
        }
        conversations_by_id.get(conversation_id).ok_or_else(|| {
            selection_failed(
                ErrorCode::ProjectConflict,
                format!("selected conversation {conversation_id} is not in fresh discovery"),
            )
        })?;
    }

    Ok(CreatePackageRequest {
        codex_home: inventory.codex_home.clone(),
        project_paths,
        conversation_ids: selection.conversation_ids,
        output_path,
        source_device_id: inventory.source_device_id,
        skill_paths: resolve_optional_paths(&selection.skill_ids, &inventory.skills, "skill")?,
        plugin_paths: resolve_optional_paths(&selection.plugin_ids, &inventory.plugins, "plugin")?,
        generated_image_paths: resolve_optional_paths(
            &selection.generated_image_ids,
            &inventory.generated_images,
            "generated image",
        )?,
    })
}

fn resolve_optional_paths(
    selected_ids: &[Uuid],
    entries: &[crate::core::models::OptionalContentEntry],
    kind: &str,
) -> Result<Vec<PathBuf>, RehomeError> {
    let available = entries
        .iter()
        .map(|entry| (entry.content_id, &entry.source_path))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    selected_ids
        .iter()
        .map(|id| {
            if !seen.insert(*id) {
                return Err(selection_failed(
                    ErrorCode::ProjectConflict,
                    format!("{kind} selection contains duplicates"),
                ));
            }
            available
                .get(id)
                .map(|path| (*path).clone())
                .ok_or_else(|| {
                    selection_failed(
                        ErrorCode::ProjectConflict,
                        format!("selected {kind} {id} is not in fresh discovery"),
                    )
                })
        })
        .collect()
}

pub(crate) fn validate_rollback_action(
    status: RecoveryStatus,
    action: RollbackAction,
) -> Result<(), RehomeError> {
    let valid = match action {
        RollbackAction::Rollback => status == RecoveryStatus::Committed,
        RollbackAction::Resume => matches!(
            status,
            RecoveryStatus::Prepared
                | RecoveryStatus::Applying
                | RecoveryStatus::Verifying
                | RecoveryStatus::RollingBack
                | RecoveryStatus::RollbackFailed
        ),
    };
    if valid {
        Ok(())
    } else {
        Err(selection_failed(
            ErrorCode::RollbackFailed,
            "rollback action does not match the transaction status",
        ))
    }
}

pub(crate) fn rollback_transaction_by_id(
    transaction_id: Uuid,
) -> Result<TransactionSummary, RehomeError> {
    core_transaction_summary(transaction_id)?.ok_or_else(|| {
        selection_failed(
            ErrorCode::RollbackFailed,
            "transaction was not found for rollback",
        )
    })
}

pub(crate) fn open_transaction_by_id(
    transaction_id: Uuid,
) -> Result<TransactionSummary, RehomeError> {
    core_transaction_summary(transaction_id)
        .map_err(|error| open_failed(error.message))?
        .ok_or_else(|| open_failed("transaction was not found for open operation"))
}

fn authorize_open_path(
    path: &Path,
    transaction_id: Uuid,
    restored_only: bool,
) -> Result<PathBuf, RehomeError> {
    let canonical = canonical_existing(path)?;
    let transaction = open_transaction_by_id(transaction_id)?;
    authorize_transaction_path(&canonical, &transaction, restored_only)?;
    Ok(canonical)
}

pub(crate) fn authorize_transaction_path(
    canonical: &Path,
    transaction: &TransactionSummary,
    restored_only: bool,
) -> Result<(), RehomeError> {
    let exact_restored_project = transaction.restored_project_paths.iter().any(|path| {
        fs::canonicalize(path).is_ok_and(|canonical_project| canonical_project == canonical)
    });
    let exact_transaction_backup = !restored_only
        && fs::canonicalize(&transaction.transaction_backup_path)
            .is_ok_and(|canonical_backup| canonical_backup == canonical);

    if exact_restored_project || exact_transaction_backup {
        Ok(())
    } else {
        Err(open_failed(
            "path is not an exact object owned by the selected transaction",
        ))
    }
}

fn canonical_save_path(selected: FilePath) -> Result<PathBuf, RehomeError> {
    let mut path = selected_path(selected)?;
    if !has_rehome_extension(&path) {
        path.set_extension("rehome");
    }
    validate_local_dialog_path(&path)?;
    let parent = path
        .parent()
        .ok_or_else(|| selection_failed(ErrorCode::PackageInvalid, "save path has no parent"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| selection_failed(ErrorCode::PackageInvalid, "save path has no file name"))?;
    let parent = canonical_existing_directory(parent)?;
    let output = parent.join(file_name);
    validate_local_dialog_path(&output)?;
    Ok(output)
}

fn selected_path(selected: FilePath) -> Result<PathBuf, RehomeError> {
    selected.into_path().map_err(|error| {
        selection_failed(
            ErrorCode::RestoreFailed,
            format!("native selection is not a local filesystem path: {error}"),
        )
    })
}

pub(crate) fn validate_local_dialog_path(path: &Path) -> Result<(), RehomeError> {
    let supported = if !path.is_absolute() {
        false
    } else {
        match path.components().next() {
            Some(Component::Prefix(prefix)) => {
                matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            }
            Some(Component::RootDir) => true,
            _ => false,
        }
    };
    if !supported {
        return Err(selection_failed(
            ErrorCode::RestoreFailed,
            "native selection must be an absolute local path",
        ));
    }
    Ok(())
}

fn canonical_existing_file(path: &Path) -> Result<PathBuf, RehomeError> {
    let canonical = canonical_existing(path)?;
    if !canonical.is_file() {
        return Err(selection_failed(
            ErrorCode::PackageInvalid,
            "selected path is not a regular file",
        ));
    }
    Ok(canonical)
}

fn canonical_existing_directory(path: &Path) -> Result<PathBuf, RehomeError> {
    validate_local_dialog_path(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        selection_failed(
            ErrorCode::RestoreFailed,
            format!("could not inspect selected directory: {error}"),
        )
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(selection_failed(
            ErrorCode::RestoreFailed,
            "selected path is not a regular directory",
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|error| {
        selection_failed(
            ErrorCode::RestoreFailed,
            format!("could not canonicalize selected directory: {error}"),
        )
    })?;
    validate_local_dialog_path(&canonical)?;
    Ok(canonical)
}

fn validate_restore_location_separation(
    projects_root: &Path,
    backup_root: &Path,
) -> Result<(), RehomeError> {
    if projects_root.starts_with(backup_root) || backup_root.starts_with(projects_root) {
        return Err(selection_failed(
            ErrorCode::RestoreFailed,
            "项目目录和事务备份目录必须是两个互不包含的目录",
        ));
    }
    Ok(())
}

fn default_unused_projects_root(codex_home: &Path) -> Result<PathBuf, RehomeError> {
    let parent = codex_home.parent().ok_or_else(|| {
        selection_failed(
            ErrorCode::RestoreFailed,
            "could not derive an unused project location from the Codex data path",
        )
    })?;
    Ok(parent.join("ReHome Projects"))
}

fn canonical_existing(path: &Path) -> Result<PathBuf, RehomeError> {
    validate_local_dialog_path(path)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| open_failed(format!("could not inspect path: {error}")))?;
    if (!metadata.is_file() && !metadata.is_dir()) || metadata.file_type().is_symlink() {
        return Err(open_failed("path is not a regular file or directory"));
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| open_failed(format!("could not canonicalize path: {error}")))?;
    validate_local_dialog_path(&canonical)?;
    Ok(canonical)
}

fn validate_package_file_identity(grant: &PackageGrant) -> Result<(), RehomeError> {
    let current = package_file_identity(&grant.path)?;
    if current != grant.file_identity {
        return Err(selection_failed(
            ErrorCode::PackageInvalid,
            "selected package file identity changed after inspection",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn package_file_identity(path: &Path) -> Result<String, RehomeError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let file = fs::File::open(path).map_err(|error| {
        selection_failed(
            ErrorCode::PackageInvalid,
            format!("could not open selected package identity: {error}"),
        )
    })?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let result = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) };
    if result == 0 {
        return Err(selection_failed(
            ErrorCode::PackageInvalid,
            format!(
                "could not inspect selected package identity: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    Ok(format!(
        "{}:{:08x}{:08x}:{}:{}:{}:{}",
        information.dwVolumeSerialNumber,
        information.nFileIndexHigh,
        information.nFileIndexLow,
        information.nFileSizeHigh,
        information.nFileSizeLow,
        information.ftLastWriteTime.dwHighDateTime,
        information.ftLastWriteTime.dwLowDateTime
    ))
}

#[cfg(unix)]
fn package_file_identity(path: &Path) -> Result<String, RehomeError> {
    use std::os::unix::fs::MetadataExt;

    let file = fs::File::open(path).map_err(|error| {
        selection_failed(
            ErrorCode::PackageInvalid,
            format!("could not open selected package identity: {error}"),
        )
    })?;
    let metadata = file.metadata().map_err(|error| {
        selection_failed(
            ErrorCode::PackageInvalid,
            format!("could not inspect selected package identity: {error}"),
        )
    })?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec()
    ))
}

#[cfg(not(any(windows, unix)))]
fn package_file_identity(path: &Path) -> Result<String, RehomeError> {
    let metadata = fs::metadata(path).map_err(|error| {
        selection_failed(
            ErrorCode::PackageInvalid,
            format!("could not inspect selected package identity: {error}"),
        )
    })?;
    Ok(format!("{}:{:?}", metadata.len(), metadata.modified().ok()))
}

fn has_rehome_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rehome"))
}

async fn run_blocking<T, F>(code: ErrorCode, operation: F) -> Result<T, RehomeError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, RehomeError> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| selection_failed(code, format!("background operation failed: {error}")))?
}

fn current_source_os() -> SourceOs {
    if cfg!(target_os = "macos") {
        SourceOs::Macos
    } else {
        SourceOs::Windows
    }
}

fn selection_failed(code: ErrorCode, message: impl Into<String>) -> RehomeError {
    RehomeError::new(code, message)
}

fn open_failed(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::RestoreFailed, message)
}

#[cfg(test)]
mod support_workflow_tests {
    use super::*;
    #[test]
    fn help_storage_failure_preserves_original_error_and_memory_context() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("not-a-directory");
        fs::write(&blocked, "keep").unwrap();
        let service = SupportService::with_root(blocked);
        let result =
            tauri::async_runtime::block_on(run_supported(Stage::Inspect, service.clone(), |_| {
                Err::<(), _>(RehomeError::new(
                    ErrorCode::ChecksumMismatch,
                    "original checksum error",
                ))
            }))
            .unwrap_err();
        assert_eq!(result.error.code, ErrorCode::ChecksumMismatch);
        assert_eq!(result.error.message, "original checksum error");
        let snapshot = service.incident(result.support_id).unwrap();
        let (preview, path) = service.preview(&snapshot, Locale::En);
        assert!(!preview.saved);
        assert!(path.is_none());
        assert!(preview.codex_text.contains("checksum_mismatch"));
        assert!(!preview.codex_text.contains("not-a-directory"));
        assert!(service.incident(Uuid::new_v4()).is_err());
    }
    #[test]
    fn cancelled_and_successful_non_import_operations_do_not_create_incidents() {
        let root = tempfile::tempdir().unwrap();
        let support_root = root.path().join("support");
        let service = SupportService::with_root(support_root.clone());
        let result = tauri::async_runtime::block_on(run_supported(Stage::Inspect, service, |_| {
            Ok(None::<()>)
        }))
        .unwrap();
        assert!(result.is_none());
        assert!(!support_root.exists());
    }
}

const PROFILE_IN_USE: &str =
    "当前数据目录仍在使用。请完全退出使用该目录的 Codex、ChatGPT 或相关扩展，再重试。";

fn ensure_codex_desktop_is_closed(home: &Path) -> Result<(), RehomeError> {
    if codex_desktop_is_running(home)? {
        return Err(RehomeError::new(ErrorCode::CodexRunning, PROFILE_IN_USE));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn ensure_session_export_idle(home: &Path) -> Result<(), RehomeError> {
    ensure_codex_desktop_is_closed(home)
}

#[cfg(windows)]
const WINDOWS_CODEX_PROCESS_NAMES: &[&str] = &[
    "codex.exe",
    "codex-code-mode-host.exe",
    "ChatGPT.exe",
    "extension-host.exe",
];

#[cfg(windows)]
fn codex_desktop_is_running(_home: &Path) -> Result<bool, RehomeError> {
    for process_name in WINDOWS_CODEX_PROCESS_NAMES {
        if tasklist_reports_process(process_name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(windows)]
fn tasklist_reports_process(process_name: &str) -> Result<bool, RehomeError> {
    let filter = format!("IMAGENAME eq {process_name}");
    let output = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .output()
        .map_err(|error| {
            RehomeError::new(
                ErrorCode::CodexRunning,
                format!("could not check whether Codex is running: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(RehomeError::new(
            ErrorCode::CodexRunning,
            "could not check whether Codex is running",
        ));
    }
    Ok(tasklist_csv_has_process(
        &String::from_utf8_lossy(&output.stdout),
        process_name,
    ))
}

#[cfg(windows)]
fn tasklist_csv_has_process(output: &str, process_name: &str) -> bool {
    let expected = format!("\"{}\"", process_name.to_ascii_lowercase());
    output
        .to_ascii_lowercase()
        .lines()
        .any(|line| line.trim_start().starts_with(&expected))
}

#[cfg(target_os = "macos")]
fn process_check_error(error: impl std::fmt::Display) -> RehomeError {
    RehomeError::new(
        ErrorCode::CodexRunning,
        format!("无法确认 Codex 数据目录是否空闲。{error}"),
    )
}

#[cfg(target_os = "macos")]
fn process_ids(status: Option<i32>, stdout: &[u8]) -> Result<Option<String>, RehomeError> {
    if status == Some(1) && stdout.is_empty() {
        return Ok(None);
    }
    let pids = std::str::from_utf8(stdout)
        .map_err(process_check_error)?
        .lines()
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(process_check_error)?;
    if status != Some(0) || pids.is_empty() {
        return Err(process_check_error("pgrep failed"));
    }
    Ok(Some(
        pids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(","),
    ))
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileUse {
    Full,
    SessionExport,
    SessionImport,
}

#[cfg(target_os = "macos")]
fn ensure_restore_idle(plan: &RestorePlan, mode: PackageMode) -> Result<(), RehomeError> {
    let home = &plan.target_codex_home;
    // A sessions-only manifest must not relax checks for a plan that writes plugins.
    let session_targets = plan.operations.iter().all(|op| {
        let Ok(path) = op.target.strip_prefix(home) else {
            return false;
        };
        ["sessions", "archived_sessions", "attachments"]
            .iter()
            .any(|root| path.starts_with(root))
            || matches!(
                op.package_source.as_str(),
                "codex/session_index.jsonl"
                    | "codex/metadata/threads.json"
                    | "codex/metadata/paginated-history.jsonl"
            ) && path.components().count() == 1
    });
    let scope = if mode == PackageMode::SessionsOnly && session_targets {
        ProfileUse::SessionImport
    } else {
        ProfileUse::Full
    };
    check_profile_handles(home, scope)
}

#[cfg(not(target_os = "macos"))]
fn ensure_restore_idle(plan: &RestorePlan, _mode: PackageMode) -> Result<(), RehomeError> {
    ensure_codex_desktop_is_closed(&plan.target_codex_home)
}

#[cfg(target_os = "macos")]
fn matching_process_ids(pattern: &str) -> Result<Option<String>, RehomeError> {
    // macOS 的 pgrep 默认忽略祖先进程。由 Codex 启动 ReHome 时也必须检查启动者。
    let processes = Command::new("/usr/bin/pgrep")
        .args(["-a", "-x", pattern])
        .output()
        .map_err(process_check_error)?;
    process_ids(processes.status.code(), &processes.stdout)
}

// Only show process names from a known set. Never include file paths, full
// command lines or arguments in the user-facing list of processes.
#[cfg(target_os = "macos")]
fn profile_blockers(home: &Path, files: &[u8], scope: ProfileUse) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut blockers = Vec::new();
    let mut pid = None;
    let mut name = "Codex";
    let mut reported = false;
    let mut chrome_helper = false;
    let mut fd: &[u8] = &[];
    for field in files.split(|byte| *byte == 0) {
        // lsof -F0 puts a newline before each process or file descriptor.
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        if let Some(id) = field.strip_prefix(b"p") {
            pid = std::str::from_utf8(id)
                .ok()
                .and_then(|s| s.parse::<u32>().ok());
            reported = false;
            name = "Codex";
            chrome_helper = false;
            fd = &[];
        } else if let Some(command) = field.strip_prefix(b"c") {
            chrome_helper = command == b"ChatGPT for Chrome";
            name = if chrome_helper {
                "ChatGPT for Chrome"
            } else if command.starts_with(b"ChatGPT") {
                "ChatGPT"
            } else if command.starts_with(b"codex") {
                "codex"
            } else {
                "Codex"
            };
        } else if let Some(descriptor) = field.strip_prefix(b"f") {
            fd = descriptor;
        } else if let Some(path) = field.strip_prefix(b"n") {
            let path = Path::new(OsStr::from_bytes(path));
            let Ok(relative) = path.strip_prefix(home) else {
                continue;
            };
            // The browser helper can outlive ChatGPT. Its working directory and
            // mapped executable are not open session files. Keep checking all
            // other descriptors, including other files opened by this same PID.
            let unrelated = match scope {
                ProfileUse::Full => false,
                ProfileUse::SessionExport => {
                    fd == b"cwd"
                        || relative.starts_with("plugins/cache")
                        || relative.starts_with("tmp")
                }
                ProfileUse::SessionImport => {
                    chrome_helper
                        && relative.starts_with("plugins/cache")
                        && (fd == b"cwd"
                            || (fd == b"txt"
                                && relative.file_name() == Some(OsStr::new("ChatGPT for Chrome"))))
                }
            };
            if reported || unrelated {
                continue;
            }
            blockers.push(match pid {
                Some(id) => format!("{name} (PID {id})"),
                None => name.to_owned(),
            });
            reported = true;
        }
    }
    blockers
}

#[cfg(target_os = "macos")]
fn codex_open_files() -> Result<Vec<u8>, RehomeError> {
    let Some(pids) = matching_process_ids("(Codex|ChatGPT|codex)([[:space:]-].*)?")? else {
        return Ok(Vec::new());
    };
    let files = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-F0pcfn", "-p", &pids])
        .output()
        .map_err(process_check_error)?;
    if !files.status.success() || files.stdout.is_empty() {
        return Err(process_check_error("lsof failed"));
    }
    Ok(files.stdout)
}

#[cfg(target_os = "macos")]
fn ensure_session_export_idle(home: &Path) -> Result<(), RehomeError> {
    check_profile_handles(home, ProfileUse::SessionExport)
}

#[cfg(target_os = "macos")]
fn check_profile_handles(home: &Path, scope: ProfileUse) -> Result<(), RehomeError> {
    let home = fs::canonicalize(home).map_err(process_check_error)?;
    let blockers = profile_blockers(&home, &codex_open_files()?, scope);
    if !blockers.is_empty() {
        return Err(RehomeError::new(
            ErrorCode::CodexRunning,
            format!("{PROFILE_IN_USE}\n{}", blockers.join(", ")),
        ));
    }
    Ok(())
}

// Rollback always requires the entire target profile to be idle.
#[cfg(target_os = "macos")]
fn codex_desktop_is_running(home: &Path) -> Result<bool, RehomeError> {
    let files = codex_open_files()?;
    if files.is_empty() {
        return Ok(false);
    }
    let home = fs::canonicalize(home).map_err(process_check_error)?;
    Ok(!profile_blockers(&home, &files, ProfileUse::Full).is_empty())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn codex_desktop_is_running(_home: &Path) -> Result<bool, RehomeError> {
    Ok(false)
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    #[cfg(target_os = "macos")]
    fn uses_codex_home(home: &Path, files: &[u8]) -> bool {
        !profile_blockers(home, files, ProfileUse::Full).is_empty()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_process_lookup_includes_the_launching_process() {
        let ids = matching_process_ids(".*").unwrap().unwrap();
        let launcher = std::process::id().to_string();
        assert!(ids.split(',').any(|pid| pid == launcher));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_only_blocks_handles_in_the_selected_profile() {
        assert_eq!(process_ids(Some(1), b"").unwrap(), None);
        assert_eq!(
            process_ids(Some(0), b"42\n49\n").unwrap().as_deref(),
            Some("42,49")
        );
        assert!(process_ids(Some(2), b"").is_err());
        assert!(process_ids(None, b"42\n").is_err());
        assert!(process_ids(Some(0), b"invalid").is_err());
        let home = Path::new("/test/me/.codex");
        assert!(!uses_codex_home(
            home,
            b"p42\0\nn/test/me/.codex-other/state_5.sqlite\0"
        ));
        assert!(uses_codex_home(
            home,
            b"p42\0\nf4\0n/test/me/.codex/state_5.sqlite-wal\0\n"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn chrome_plugin_executable_alone_does_not_block_session_import() {
        let home = Path::new("/test/me/.codex");
        let helper = b"p42\0cChatGPT for Chrome\0\nfcwd\0n/test/me/.codex/plugins/cache/example/arm64\0\nftxt\0n/test/me/.codex/plugins/cache/example/arm64/ChatGPT for Chrome\0\n";
        assert!(
            profile_blockers(home, helper, ProfileUse::SessionImport).is_empty(),
            "plugin executable blocked import"
        );
        assert!(uses_codex_home(home, helper));
        for file in [
            "state_5.sqlite-wal",
            "thread_history_1.sqlite",
            "session_index.jsonl",
            "sessions/active.jsonl",
            "archived_sessions/one.jsonl",
            "plugins/cache/open",
            "tmp/lock",
            "other",
        ] {
            let mut files = helper.to_vec();
            files.extend_from_slice(format!("f5\0n/test/me/.codex/{file}\0").as_bytes());
            assert_eq!(
                profile_blockers(home, &files, ProfileUse::SessionImport),
                ["ChatGPT for Chrome (PID 42)"]
            );
        }
        let mut files = helper.to_vec();
        files.extend_from_slice(b"p43\0ccodex\0\nfcwd\0n/test/me/.codex/plugins/cache/example\0\nf6\0n/test/me/.codex/state_5.sqlite\0");
        assert_eq!(
            profile_blockers(home, &files, ProfileUse::SessionImport),
            ["codex (PID 43)"]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn session_export_ignores_plugin_and_temp_handles_but_keeps_real_writers_blocking() {
        let home = Path::new("/test/me/.codex");
        let unrelated = b"p11\0cChatGPT for Chrome\0\nfcwd\0n/test/me/.codex/plugins/cache/demo\0\nf1\0n/test/me/.codex/plugins/cache/demo/bin\0\np12\0ccodex\0\nf2\0n/test/me/.codex/tmp/demo\0";
        assert!(
            uses_codex_home(home, unrelated),
            "the import guard remains conservative"
        );
        assert!(
            profile_blockers(home, unrelated, ProfileUse::SessionExport).is_empty(),
            "unrelated plugin/temp handles must not block session export"
        );
        let files = b"p11\0cChatGPT\0\nf1\0n/test/me/.codex/.codex-global-state.sqlite\0\np12\0ccodex\0\nf2\0n/test/me/.codex/state_5.sqlite-wal\0\nf3\0n/test/me/.codex/sessions/example.jsonl\0\np13\0cCodex\0\nf1\0n/test/me/.codex-other/state_5.sqlite\0";
        assert_eq!(
            profile_blockers(home, files, ProfileUse::SessionExport),
            ["ChatGPT (PID 11)", "codex (PID 12)"]
        );
    }

    fn test_project(name: &str, source_path: &str) -> ProjectEntry {
        ProjectEntry {
            project_id: Uuid::new_v4(),
            name: name.into(),
            source_path: source_path.into(),
            source_available: true,
            archive_path: String::new(),
            file_count: 0,
            content_bytes: 0,
            git_remote: None,
            git_branch: None,
            git_head: None,
        }
    }

    #[test]
    fn windows_secondary_workspaces_match_canonical_paths_without_selecting_children() {
        let projects = [
            test_project("first", r"\\?\C:\Code\One"),
            test_project("second", r"\\?\D:\Other\Two"),
            test_project("child", r"D:\Other\Two\Nested"),
            test_project("sibling", r"D:\Other\TwoMore"),
        ];
        let roots = [
            serde_json::json!(r"C:\Code\One"),
            serde_json::json!("d:/other/two"),
        ];
        assert_eq!(
            referenced_workspace_ids(&projects, &roots).collect::<Vec<_>>(),
            [projects[0].project_id, projects[1].project_id]
        );
    }

    #[test]
    fn legacy_mappings_are_reused_only_for_the_same_package() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let projects = [test_project("code", "/source/code")];
        fs::create_dir(root.join("code")).unwrap();
        let select = |package, preview| {
            select_project_folders(
                &root.join(MAPPING_FILE),
                &projects,
                mapping_namespace(Uuid::nil(), package),
                &root.join("codex"),
                &root.join("backups"),
                preview,
                |_, _| {
                    assert!(!preview);
                    Ok(Some(root.join("code")))
                },
            )
            .unwrap()
        };
        let package = Uuid::new_v4();
        let chosen = select(package, false).unwrap();
        assert_eq!(select(package, true), Some(chosen));
        assert!(select(Uuid::new_v4(), true).is_none());
        let device = Uuid::new_v4();
        assert_eq!(
            mapping_namespace(device, package),
            mapping_namespace(device, Uuid::new_v4())
        );
    }

    #[test]
    fn invalid_mapping_is_backed_up_only_after_a_complete_manual_selection() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let file = root.join(MAPPING_FILE);
        let broken = b"{broken";
        fs::write(&file, broken).unwrap();
        let device = Uuid::new_v4();
        let projects = [
            test_project("code", "/source/code"),
            test_project("docs", "/source/docs"),
        ];
        for project in &projects {
            fs::create_dir(root.join(&project.name)).unwrap();
        }
        let select = |preview: bool, cancel: bool| {
            select_project_folders(
                &file,
                &projects,
                device,
                &root.join("codex"),
                &root.join("backups"),
                preview,
                |project, _| {
                    assert!(!preview);
                    Ok((!cancel || project.name != "docs").then(|| root.join(&project.name)))
                },
            )
            .unwrap()
        };
        assert!(select(true, false).is_none());
        assert!(select(false, true).is_none());
        assert_eq!(fs::read(&file).unwrap(), broken);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
        let chosen = select(false, false).unwrap();
        assert_eq!(chosen.len(), 2);
        assert_eq!(select(true, false), Some(chosen));
        let backups = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("session-project-mappings.invalid-")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), broken);
    }

    #[test]
    fn manual_selection_does_not_overwrite_a_concurrently_repaired_mapping() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let file = root.join(MAPPING_FILE);
        fs::write(&file, b"{broken").unwrap();
        fs::create_dir(root.join("code")).unwrap();
        let result = select_project_folders(
            &file,
            &[test_project("code", "/source/code")],
            Uuid::new_v4(),
            &root.join("codex"),
            &root.join("backups"),
            false,
            |_, _| {
                fs::write(&file, b"{}").unwrap();
                Ok(Some(root.join("code")))
            },
        );
        assert!(result.unwrap_err().message.contains("目录映射已变化"));
        assert_eq!(fs::read(&file).unwrap(), b"{}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[test]
    fn project_picker_remembers_only_valid_choices_from_the_same_source() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let file = root.join(MAPPING_FILE);
        let home = root.join("codex");
        let backup = root.join("backups");
        let source = Uuid::new_v4();
        let projects = ["one", "two"].map(|name| {
            fs::create_dir(root.join(name)).unwrap();
            test_project(name, &format!("/old/{name}"))
        });
        let select = |projects: &[ProjectEntry], expected: &str| {
            select_project_folders(
                &file,
                projects,
                source,
                &home,
                &backup,
                false,
                |project, _| {
                    assert_eq!(project.name, expected);
                    Ok(Some(root.join(expected)))
                },
            )
            .unwrap()
            .unwrap()
        };
        let preview = |device| {
            select_project_folders(&file, &projects, device, &home, &backup, true, |_, _| {
                panic!("preview must not open a picker")
            })
            .unwrap()
        };
        assert!(preview(source).is_none());
        assert_eq!(select(&projects[..1], "one").len(), 1);
        assert_eq!(preview(source).unwrap().len(), 1);
        assert!(preview(Uuid::new_v4()).is_none());
        assert_eq!(select(&projects, "two").len(), 2);
        fs::rename(root.join("one"), root.join("moved")).unwrap();
        let remaining = preview(source).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[&projects[1].project_id], root.join("two"));
    }

    #[test]
    fn selected_preview_survives_in_flight_work_but_expired_requests_fail(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let home = root.join(".codex");
        let id = Uuid::new_v4();
        fs::create_dir_all(home.join("sessions"))?;
        fs::write(
            home.join("sessions").join(format!("rollout-{id}.jsonl")),
            format!(
                "{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":id}})
            ),
        )?;
        let path = root.join("example.rehome");
        crate::core::package::create_package_with_project_references(
            CreatePackageRequest {
                codex_home: home,
                project_paths: vec![],
                conversation_ids: vec![id],
                output_path: path.clone(),
                source_device_id: Uuid::nil(),
                skill_paths: vec![],
                plugin_paths: vec![],
                generated_image_paths: vec![],
            },
            &[],
        )?;
        let state = WorkflowState::default();
        let preview = core_inspect_package(&path)?;
        let id = state.select_import(&preview)?;
        let selected = state.resolve_package(id)?;
        assert!(Arc::ptr_eq(&selected, &state.resolve_package(id)?));

        // Simulate a long-running request without sleeping for the grant lifetime.
        state.grants().packages.get_mut(&id).unwrap().expires_at = Instant::now();
        assert!(state.resolve_package(id).is_err());
        assert_eq!(*selected, preview);
        assert!(state.grants().selected_import.is_none());

        let next = state.select_import(&preview)?;
        fs::write(&path, b"changed in place")?;
        assert!(state.resolve_package(next).is_err());
        Ok(())
    }

    #[test]
    fn busy_preview_keeps_its_mode_and_gets_a_new_retry_window() {
        let state = WorkflowState::default();
        let id = Uuid::new_v4();
        state.grant_plan(id, PathBuf::from("backups")).unwrap();
        let old_expiry = Instant::now() + Duration::from_secs(10);
        {
            let mut grants = state.grants();
            let grant = grants.plans.get_mut(&id).unwrap();
            grant.value.mode = PackageMode::SessionsOnly;
            grant.expires_at = old_expiry;
        }
        let claim = state.claim_plan(id).unwrap();
        assert_eq!(claim.mode, PackageMode::SessionsOnly);
        claim.restore_available();
        assert!(state.grants().plans[&id].expires_at > old_expiry);
        let retry = state.claim_plan(id).unwrap();
        assert_eq!(retry.mode, PackageMode::SessionsOnly);
        assert!(state.claim_plan(id).is_err());
    }

    #[test]
    fn pruning_expired_capabilities_keeps_in_flight_restore_plans() {
        let plan_id = Uuid::new_v4();
        let mut grants = WorkflowGrants::default();
        grants.plans.insert(
            plan_id,
            Timed {
                value: RestorePlanGrant {
                    mode: PackageMode::Full,
                    backup_root: PathBuf::from("C:\\backups"),
                    state: GrantState::InFlight,
                    package_facts: None,
                },
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );

        grants.prune();

        assert!(grants.plans.contains_key(&plan_id));
    }

    #[test]
    fn restore_locations_must_not_overlap() {
        let root = PathBuf::from("/restore");
        assert!(validate_restore_location_separation(&root, &root).is_err());
        assert!(validate_restore_location_separation(&root, &root.join("backups")).is_err());
        assert!(validate_restore_location_separation(
            &root.join("projects"),
            &root.join("backups")
        )
        .is_ok());
    }

    #[test]
    fn conversation_only_restore_uses_a_non_overlapping_placeholder_project_root() {
        let parent = PathBuf::from("root").join("user");
        let codex_home = parent.join(".codex");
        let projects_root = default_unused_projects_root(&codex_home).unwrap();

        assert_eq!(projects_root, parent.join("ReHome Projects"));
        assert!(!projects_root.starts_with(&codex_home));
        assert!(!codex_home.starts_with(&projects_root));
    }

    #[cfg(windows)]
    #[test]
    fn tasklist_process_detection_uses_the_csv_image_name() {
        assert!(tasklist_csv_has_process(
            "\"codex.exe\",\"123\",\"Console\",\"1\",\"100 K\"\r\n",
            "codex.exe"
        ));
        assert!(!tasklist_csv_has_process(
            "INFO: No tasks are running which match the specified criteria.\r\n",
            "codex.exe"
        ));
        assert!(WINDOWS_CODEX_PROCESS_NAMES.contains(&"ChatGPT.exe"));
        assert!(WINDOWS_CODEX_PROCESS_NAMES.contains(&"extension-host.exe"));
    }
}
