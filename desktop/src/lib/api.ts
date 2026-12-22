import { Channel, invoke } from "@tauri-apps/api/core";

import type {
  CodexInventory,
  ConfigurationDifference,
  CreatePackageReport,
  CreatePackageRequest,
  ExportHistory,
  ExportProgress,
  ImportProgress,
  FileConflictResolution,
  PackagePreview,
  RegistrationStatus,
  RestoreOptions,
  RestoreLocationSelection,
  RestorePlan,
  RestoreReport,
  RollbackAction,
  RollbackReport,
  TransactionHistory,
  SupportSource,
  SupportPreview,
  RecheckReport,
} from "./types";

export function prepareSupport(source: SupportSource, locale: "zh-CN" | "en", userNote?: string, failureConfirmed = false): Promise<SupportPreview> {
  return invoke("prepare_support", { selection: { source, locale, user_note: userNote ?? null, failure_confirmed: failureConfirmed } });
}
export function copySupportText(supportId: string, kind: "codex" | "github", locale: "zh-CN" | "en"): Promise<void> {
  return invoke("copy_support_text", { selection: { support_id: supportId, kind, locale } });
}
export function openSupportIssue(supportId: string, locale: "zh-CN" | "en"): Promise<"opened" | "copy_required"> {
  return invoke("open_support_issue", { selection: { support_id: supportId, locale } });
}
export function recheckSupport(supportId: string): Promise<RecheckReport> {
  return invoke("recheck_support", { selection: { support_id: supportId } });
}

export function discoverCodex(): Promise<CodexInventory> {
  return invoke("discover_codex");
}

async function invokeWithProgress<T, P>(
  command: string,
  args: Record<string, unknown>,
  onProgress: (progress: P) => void,
): Promise<T> {
  const channel = new Channel<P>(onProgress);
  try {
    return await invoke<T>(command, { ...args, onProgress: channel });
  } finally {
    // An IPC message queued before a failure or cancellation must not update a retry.
    channel.onmessage = () => {};
  }
}

export function createPackage(
  selection: CreatePackageRequest,
  onProgress: (progress: ExportProgress) => void,
): Promise<CreatePackageReport | null> {
  return invokeWithProgress("create_package", { selection }, onProgress);
}

type ImportListener = (progress: ImportProgress) => void;

export function inspectPackage(onProgress: ImportListener): Promise<PackagePreview | null> {
  return invokeWithProgress("inspect_package", {}, onProgress);
}

export function rememberExportPackage(): Promise<ExportHistory | null> {
  return invoke("remember_export_package");
}

export async function selectRestoreDestinations(
  packageSelectionId: string,
  reuseSavedMappings: boolean,
  onProgress: ImportListener,
): Promise<RestoreLocationSelection | null> {
  const response = await invokeWithProgress<
    | ({ action: "destinations" } & RestoreLocationSelection)
    | { action: "plan"; plan: RestorePlan }
    | null, ImportProgress
  >("build_restore_plan", {
    request: {
      action: "select_destinations",
      package_selection_id: packageSelectionId,
      ...(reuseSavedMappings ? { reuse_saved_mappings: true } : {}),
    },
  }, onProgress);
  return response?.action === "destinations" ? response : null;
}

export async function buildRestorePlan(
  packageSelectionId: string,
  destinationSelectionId: string,
  conflictResolution: FileConflictResolution | undefined,
  copyConflictingConversations: boolean,
  onProgress: ImportListener,
): Promise<RestorePlan> {
  const response = await invokeWithProgress<{
    action: "plan";
    plan: RestorePlan;
    configuration_differences?: ConfigurationDifference[] | null;
  } | null, ImportProgress>(
    "build_restore_plan",
    {
      request: {
        action: "build",
        package_selection_id: packageSelectionId,
        destination_selection_id: destinationSelectionId,
        conflict_resolution: conflictResolution,
        ...(copyConflictingConversations ? { copy_conflicting_conversations: true } : {}),
      },
    },
    onProgress,
  );
  if (response?.action !== "plan") throw new Error("恢复位置选择已取消");
  return { ...response.plan, configuration_differences: response.configuration_differences };
}

export function applyRestore(planId: string, options: RestoreOptions, onProgress: ImportListener): Promise<RestoreReport> {
  return invokeWithProgress("apply_restore", { selection: { plan_id: planId, ...options } }, onProgress);
}

export function listTransactions(): Promise<TransactionHistory> {
  return invoke("list_transactions");
}

export function rollbackTransaction(
  transactionId: string,
  action: RollbackAction,
): Promise<RollbackReport> {
  return invoke("rollback_transaction", {
    selection: { transaction_id: transactionId, action },
  });
}

export function openPath(pathOrObjectId: string, transactionId?: string): Promise<void> {
  const selection = transactionId
    ? { kind: "transaction", path: pathOrObjectId, transaction_id: transactionId }
    : { kind: "granted", object_id: pathOrObjectId };
  return invoke("open_path", { selection });
}

export function openRestoredThread(
  path: string,
  transactionId: string,
): Promise<RegistrationStatus> {
  return invoke("open_restored_thread", {
    selection: { path, transaction_id: transactionId },
  });
}
