import { UploadProgress } from "./UploadProgress";
import { DragEvent, useEffect, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  api,
  BaseCommit,
  ChangedFile,
  Commit,
  MAX_ATTACHMENT_BYTES,
  ScmOpReport,
  StoredAttachment,
  Session,
} from "../api";
import { Target } from "../connectionStore";
import { formatBytes } from "../format";
import { buildVscodeLaunch, launchVscode, vscodeReachable, VscodeLaunch } from "../vscode";
import { relTime } from "../i18n/time";
import { attentionLabel, instanceStatusLabel, isolationLabel, statusLabel } from "../i18n/labels";
import { isTerminal } from "../status";
import { useIsPhone } from "../useIsPhone";
import { shortPath } from "../paths";
import { copyText } from "../clipboard";
import { PromptSubmitter } from "../terminalTypes";
import { DiffModal, DiffMode } from "./DiffModal";
import { CommitModal } from "./CommitModal";
import { FileViewActions } from "./FileViewActions";
import { ForumModal } from "./ForumModal";
import { CopilotEntry } from "./CopilotEntry";
import { ForumIcon } from "./icons";
import { useForumSeen } from "../forumSeen";

interface Props {
  target: Target | undefined;
  session: Session | undefined;
  /** Capture the initiating session's terminal before starting an async operation. */
  preparePrompt?: () => PromptSubmitter;
}

type ConflictOperation = "merge" | "rebase";

type ConflictError = Error & { status?: number; promptSubmitted?: boolean };

/** A rebase/merge result, plus whether a restore conflict reached the agent. */
type ScmOpResult = ScmOpReport & { promptSubmitted?: boolean };

/**
 * What a rebase/merge captures when it starts, before anything is awaited: the
 * initiating session's terminal, and whether its worktree had uncommitted work.
 */
interface ScmOpContext {
  submit?: PromptSubmitter;
  dirty: boolean;
}

async function handoffConflict(
  error: ConflictError,
  operation: ConflictOperation,
  target: string,
  context?: ScmOpContext,
) {
  if (error.status !== 409) return;
  // Store the result on this mutation's error, never on a different session's
  // panel state if the user switches while Git or the delayed Enter is pending.
  error.promptSubmitted = false;
  try {
    error.promptSubmitted =
      (await context?.submit?.(conflictResolutionPrompt(operation, target, context.dirty))) ??
      false;
  } catch {
    // A lost terminal connection leaves the Git conflict available for manual retry.
  }
}

/**
 * The rebase went through, but re-applying the worktree's uncommitted changes
 * on top of it conflicted. Hand that to the same session, the same way.
 */
async function handoffRestoreConflict(
  result: ScmOpResult,
  target: string,
  submit?: PromptSubmitter,
) {
  const uncommitted = result.uncommitted;
  if (uncommitted?.state !== "conflicted") return;
  result.promptSubmitted = false;
  try {
    result.promptSubmitted =
      (await submit?.(
        restoreConflictPrompt(target, uncommitted.files, uncommitted.stash),
      )) ?? false;
  } catch {
    // As above: the conflict stays on disk for manual resolution.
  }
}

const CAREFUL =
  "Be careful: preserve the intent of both sides, and if any conflict is difficult or ambiguous, stop and leave it for a human rather than guessing.";

/**
 * Ask the session that owns this worktree to retry a conflicted operation.
 * Keep the operation as the first sentence so it is immediately actionable,
 * while explicitly leaving ambiguous decisions to the user instead of inviting
 * the agent to guess merely to make Git clean. `dirty` says the worktree had
 * uncommitted changes, which the daemon put back after aborting: the agent has
 * to keep them out of the operation, and intact, too.
 */
export function conflictResolutionPrompt(
  operation: ConflictOperation,
  target: string,
  dirty = false,
): string {
  const action =
    operation === "merge"
      ? `merge current branch to target branch ${target}, resolving conflicts`
      : `rebase current branch onto target branch ${target}, resolving conflicts`;
  const uncommitted = !dirty
    ? ""
    : operation === "merge"
      ? " This worktree also has uncommitted changes. They are not part of the merge, so leave them as they are."
      : " This worktree also has uncommitted changes: set them aside before rebasing (for example with `git rebase --autostash`) and restore them afterwards, still uncommitted.";
  return `${action}.${uncommitted} ${CAREFUL}`;
}

/** Most file names a restore-conflict prompt spells out before summarizing. */
const PROMPT_FILE_LIMIT = 20;

/**
 * Ask the session to finish re-applying its uncommitted changes after a rebase.
 * The daemon has already left git's conflict markers on disk, so this is a fix
 * in place, not a retry. The result must stay uncommitted, and `stash` lets the
 * agent read what the changes originally were.
 */
export function restoreConflictPrompt(target: string, files: string[], stash: string): string {
  const shown = files.slice(0, PROMPT_FILE_LIMIT).join(", ");
  const more =
    files.length > PROMPT_FILE_LIMIT ? `, and ${files.length - PROMPT_FILE_LIMIT} more` : "";
  return (
    `resolve the conflicts left by re-applying this worktree's uncommitted changes after the rebase onto ${target}, in: ${shown}${more}. ` +
    "Edit the conflict markers out so the uncommitted changes carry over onto the rebased code, then run `git restore --staged` on those files so they are plain uncommitted changes again. Do not commit. " +
    `The original uncommitted changes are saved at ${stash} (see \`git stash show -p ${stash}\`). ${CAREFUL}`
  );
}

type VscodeState =
  | { phase: "idle" }
  | { phase: "launching" }
  | { phase: "opened"; launch: VscodeLaunch }
  | { phase: "not-installed"; launch: VscodeLaunch }
  | { phase: "error"; message: string };

type UploadState =
  | { phase: "idle" }
  | { phase: "busy"; message: string; fraction: number }
  | { phase: "removing" }
  | { phase: "error"; message: string };

const STATUS_COLOR: Record<string, string> = {
  A: "#9ece6a",
  M: "#e0af68",
  D: "#f7768e",
  R: "#7aa2f7",
  C: "#7aa2f7",
  U: "#f7768e",
  "?": "#7b86a1",
};

/**
 * Right control-center panel: session metadata, the structural summary once a
 * session ends, and the Git changed-files list with click-to-diff.
 */
export function RightPanel({ target, session, preparePrompt }: Props) {
  const { t } = useTranslation();
  // On a phone there's no local VS Code for the vscode:// deep link to reach, so
  // the whole "Continue in VS Code" affordance is hidden (mobile shell only).
  const isPhone = useIsPhone();
  const qc = useQueryClient();
  // The file the viewer is open on, and which of its two views it opened in.
  const [diffTarget, setDiffTarget] = useState<{ file: ChangedFile; mode: DiffMode } | null>(null);
  const [commitTarget, setCommitTarget] = useState<string | null>(null);
  const [rebaseOpen, setRebaseOpen] = useState(false);
  const [rebaseOnto, setRebaseOnto] = useState("");
  const [mergeOpen, setMergeOpen] = useState(false);
  const [mergeTarget, setMergeTarget] = useState("");

  const terminal = session && isTerminal(session.status);
  const base = target?.baseUrl ?? "";

  const { data: instance } = useQuery({
    queryKey: ["instance", base, session?.id],
    queryFn: () => api.sessionWorkspace(target!, session!.id),
    enabled: !!session && !!target,
    retry: false,
  });

  const cleanup = useMutation({
    mutationFn: (force: boolean) => api.cleanupInstance(target!, session!.id, force),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["instance", base, session?.id] }),
  });

  // The workspace forum, shared by every session in this workspace. Polled
  // slowly here only to light the button when an agent has posted; the open
  // forum refreshes itself faster.
  const workspaceId = session?.workspace_id ?? null;
  const [forumOpen, setForumOpen] = useState(false);
  // The topic to open the forum at (a copilot's reviews), or null for its list.
  const [forumTopic, setForumTopic] = useState<number | null>(null);
  const openForum = (topic: number | null) => {
    setForumTopic(topic);
    setForumOpen(true);
  };
  const { data: forum } = useQuery({
    queryKey: ["forum", base, workspaceId],
    queryFn: () => api.forum(target!, workspaceId!),
    enabled: !!target && !!workspaceId,
    refetchInterval: 15000,
    retry: false,
  });
  const forumSeenId = useForumSeen(base, workspaceId);
  const forumHasNew = !!forum && forum.latest_post_id > forumSeenId;
  // Another workspace's session selected underneath: that's another forum.
  useEffect(() => setForumOpen(false), [workspaceId, base]);

  // "Continue in VS Code" launches the editor on the *client's* machine via a
  // vscode:// deep link (Remote-SSH for remote daemons). If nothing handles
  // the link, fall back to offering the VS Code download — the Zoom-link UX.
  const [vscode, setVscode] = useState<VscodeState>({ phase: "idle" });
  const [copied, setCopied] = useState(false);
  // Reset on daemon switch too: the same session reached through another
  // profile launches differently (local vs Remote-SSH).
  useEffect(() => setVscode({ phase: "idle" }), [session?.id, base]);
  useEffect(() => setCopied(false), [vscode.phase, session?.id]);

  const copyCli = async (text: string) => {
    await copyText(text);
    setCopied(true);
  };

  // Relayed nodes have no direct route from the client, so no vscode:// deep
  // link can reach them (see vscode.ts). Disable the button rather than fire a
  // link that would SSH into the relay machine.
  const vscodeCanReach = !!target && vscodeReachable(target);

  const continueInVscode = async () => {
    if (!vscodeCanReach) return;
    setVscode({ phase: "launching" });
    try {
      const info = await api.vscodeTarget(target!, session!.id);
      const launch = buildVscodeLaunch(target!, info);
      const opened = await launchVscode(launch.uri);
      setVscode({ phase: opened ? "opened" : "not-installed", launch });
    } catch (e) {
      setVscode({ phase: "error", message: String(e) });
    }
  };

  // Upload a file into the session's workspace, so the agent can reach it by
  // listing `uploads/` rather than needing a path pasted into the prompt.
  const [upload, setUpload] = useState<UploadState>({ phase: "idle" });
  const [uploaded, setUploaded] = useState<StoredAttachment[]>([]);
  const uploadBusy = upload.phase === "busy" || upload.phase === "removing";
  const [dropping, setDropping] = useState(false);
  const fileInputRef = useRef<HTMLInputElement>(null);
  // dragenter/dragleave fire for every child element the pointer crosses, so a
  // plain boolean flickers as the cursor moves over the panel's contents. Count
  // the enters instead and only clear when the last one is matched.
  const dragDepth = useRef(0);
  const uploadBatch = useRef(0);
  useEffect(() => {
    uploadBatch.current++;
    setUploaded([]);
    setUpload({ phase: "idle" });
    setDropping(false);
    dragDepth.current = 0;
  }, [session?.id, base]);

  /**
   * Upload files one at a time. Sequential rather than parallel so the progress
   * line names a single file and — more importantly — so two replace prompts can
   * never race each other for the user's attention.
   */
  const uploadFiles = async (files: File[]) => {
    if (!files.length || !target || !session || uploadBusy) return;
    // A batch can finish in the background after the user selects another session.
    const batch = ++uploadBatch.current;
    const report = (state: UploadState) => {
      if (uploadBatch.current === batch) setUpload(state);
    };
    for (const [i, file] of files.entries()) {
      // Pre-check the cap the daemon enforces anyway, so an oversize file fails
      // instantly and legibly instead of after a long upload ending in a 413.
      if (file.size > MAX_ATTACHMENT_BYTES) {
        report({
          phase: "error",
          message: t("rightPanel.upload.tooLarge", {
            name: file.name,
            size: formatBytes(file.size),
            max: formatBytes(MAX_ATTACHMENT_BYTES),
          }),
        });
        return;
      }
      const message = t("rightPanel.upload.busy", {
        name: file.name,
        index: i + 1,
        total: files.length,
      });
      const onProgress = (fraction: number) => report({ phase: "busy", message, fraction });
      try {
        let result;
        try {
          result = await api.uploadToWorkspace(target, session.id, file, file.name, false, onProgress);
        } catch (e) {
          // 409 is the daemon declining to clobber an existing file. Anything
          // else — including a directory in the way (400) — is a real failure.
          if ((e as { status?: number }).status !== 409) throw e;
          if (!confirm(t("rightPanel.upload.confirmReplace", { name: file.name }))) continue;
          result = await api.uploadToWorkspace(target, session.id, file, file.name, true, onProgress);
        }
        if (uploadBatch.current === batch) {
          setUploaded((files) => [
            ...files.filter((f) => f.filename !== result.filename),
            result,
          ]);
        }
      } catch (e) {
        report({
          phase: "error",
          message: t("rightPanel.upload.failed", {
            name: file.name,
            message: (e as Error).message,
          }),
        });
        return;
      }
    }
    report({ phase: "idle" });
    // An upload lands inside the checkout, so it shows up as an untracked file.
    qc.invalidateQueries({ queryKey: ["scm", base, session.id] });
  };

  const removeUpload = async (file: StoredAttachment) => {
    if (!session || !target || uploadBusy) return;
    const path = file.relative_path;
    if (!confirm(t("rightPanel.upload.confirmRemove", { path }))) return;
    const batch = ++uploadBatch.current;
    setUpload({ phase: "removing" });
    try {
      await api.removeWorkspaceUpload(target, session.id, file.filename);
      qc.invalidateQueries({ queryKey: ["scm", base, session.id] });
      if (uploadBatch.current !== batch) return;
      setUploaded((files) => files.filter((f) => f !== file));
      setUpload({ phase: "idle" });
    } catch (e) {
      if (uploadBatch.current !== batch) return;
      setUpload({
        phase: "error",
        message: t("rightPanel.upload.removeFailed", { path, message: (e as Error).message }),
      });
    }
  };

  // Only engage for an actual file drag — dragging selected text or a link
  // across the panel must not light up a drop target that would reject it.
  const isFileDrag = (e: DragEvent) => e.dataTransfer.types.includes("Files");

  const onDragEnter = (e: DragEvent) => {
    if (!isFileDrag(e)) return;
    dragDepth.current += 1;
    setDropping(true);
  };
  const onDragLeave = (e: DragEvent) => {
    if (!isFileDrag(e)) return;
    dragDepth.current = Math.max(0, dragDepth.current - 1);
    if (dragDepth.current === 0) setDropping(false);
  };
  const onDragOver = (e: DragEvent) => {
    if (!isFileDrag(e)) return;
    // Without this the browser refuses the drop and navigates to the file.
    e.preventDefault();
    e.dataTransfer.dropEffect = "copy";
  };
  const onDrop = (e: DragEvent) => {
    if (!isFileDrag(e)) return;
    e.preventDefault();
    dragDepth.current = 0;
    setDropping(false);
    void uploadFiles(Array.from(e.dataTransfer.files));
  };

  const { data: summary } = useQuery({
    queryKey: ["summary", base, session?.id],
    queryFn: () => api.getSummary(target!, session!.id),
    enabled: !!session && !!target && !!terminal,
    retry: false,
  });

  const { data: scm } = useQuery({
    queryKey: ["scm", base, session?.id],
    queryFn: () => api.scmStatus(target!, session!.id),
    enabled: !!session && !!target,
    refetchInterval: 2500,
    retry: false,
  });

  const { data: commits } = useQuery({
    queryKey: ["scmlog", base, session?.id],
    queryFn: () => api.scmLog(target!, session!.id, 30),
    enabled: !!session && !!target && !!scm?.is_repo,
    refetchInterval: 5000,
    retry: false,
  });

  // Branch list backing the rebase/merge target pickers; only fetched while a
  // picker is open so it doesn't poll needlessly.
  const { data: branchList, error: branchesError } = useQuery({
    queryKey: ["scmbranches", base, session?.id],
    queryFn: () => api.scmBranches(target!, session!.id),
    enabled: !!session && !!target && !!scm?.is_repo && (rebaseOpen || mergeOpen),
    retry: false,
  });

  // Refresh status + history after a source-control operation changes refs.
  const refreshScm = () => {
    qc.invalidateQueries({ queryKey: ["scm", base, session?.id] });
    qc.invalidateQueries({ queryKey: ["scmlog", base, session?.id] });
  };

  // Named `fetchRemotes`, not `fetch`, so it can't shadow the global.
  const fetchRemotes = useMutation({
    mutationFn: () => api.scmFetch(target!, session!.id),
    onSuccess: refreshScm,
  });

  const pull = useMutation({
    mutationFn: () => api.scmPull(target!, session!.id),
    onSuccess: refreshScm,
  });

  const push = useMutation({
    mutationFn: () => api.scmPush(target!, session!.id),
    onSuccess: refreshScm,
  });

  // Captured at click time, with the terminal: what the panel last saw. A rebase
  // only cares about tracked changes (untracked files stay put through it), and
  // a merge leaves both kinds behind.
  const hasTrackedChanges = !!scm?.changed_files.some((f) => !f.untracked);
  const hasAnyChanges = (scm?.changed_files_total ?? scm?.changed_files.length ?? 0) > 0;

  const rebase = useMutation<ScmOpResult, ConflictError, string, ScmOpContext>({
    mutationFn: (onto: string) => api.scmRebase(target!, session!.id, onto),
    onMutate: () => ({ submit: preparePrompt?.(), dirty: hasTrackedChanges }),
    onSuccess: async (result, onto, context) => {
      setRebaseOpen(false);
      setRebaseOnto("");
      refreshScm();
      await handoffRestoreConflict(result, onto, context?.submit);
    },
    onError: (error, onto, context) => handoffConflict(error, "rebase", onto, context),
  });

  const merge = useMutation<ScmOpResult, ConflictError, string, ScmOpContext>({
    mutationFn: (targetBranch: string) => api.scmMerge(target!, session!.id, targetBranch),
    onMutate: () => ({ submit: preparePrompt?.(), dirty: hasAnyChanges }),
    onSuccess: () => {
      setMergeOpen(false);
      setMergeTarget("");
      refreshScm();
    },
    onError: (error, targetBranch, context) =>
      handoffConflict(error, "merge", targetBranch, context),
  });

  const discardFile = useMutation({
    mutationFn: (path: string) => api.scmDiscard(target!, session!.id, path),
    onSuccess: (path) => {
      if (diffTarget?.file.path === path) setDiffTarget(null);
      qc.invalidateQueries({ queryKey: ["scm", base, session?.id] });
    },
  });

  // `attached` here means the managed worktree currently holds its recorded
  // branch. Detaching leaves the files and HEAD in place, but releases Git's
  // branch lock so the source checkout can temporarily deploy/verify it.
  const branchAttachment = useMutation({
    mutationFn: (attached: boolean) =>
      attached
        ? api.scmAttachBranch(target!, session!.id)
        : api.scmDetachBranch(target!, session!.id),
    onSuccess: refreshScm,
  });

  // Every source-control operation shares one result/error area, so starting any
  // one of them clears the others' stale output.
  const scmOps = [fetchRemotes, pull, push, rebase, merge, branchAttachment];
  const resetScmOps = () => scmOps.forEach((op) => op.reset());
  const startFetch = () => {
    resetScmOps();
    fetchRemotes.mutate();
  };
  const startPull = () => {
    resetScmOps();
    pull.mutate();
  };
  const startPush = () => {
    resetScmOps();
    push.mutate();
  };
  const startRebase = (onto: string) => {
    resetScmOps();
    rebase.mutate(onto);
  };
  const startMerge = (targetBranch: string) => {
    resetScmOps();
    merge.mutate(targetBranch);
  };
  const startBranchAttachment = (attached: boolean) => {
    resetScmOps();
    branchAttachment.mutate(attached);
  };
  const scmBusy = scmOps.some((op) => op.isPending) || discardFile.isPending;

  const recordedBranch = instance?.branch ?? null;
  const canToggleBranchAttachment =
    !!recordedBranch &&
    (instance?.isolation === "worktree" || instance?.isolation === "shared") &&
    (!!scm?.detached || scm?.branch === recordedBranch);
  const branchIsAttached = !!recordedBranch && scm?.branch === recordedBranch;

  // Don't carry an open picker or a previous session's SCM output onto the next
  // session (this panel is reused, not remounted, across selections).
  useEffect(() => {
    setRebaseOpen(false);
    setRebaseOnto("");
    setMergeOpen(false);
    setMergeTarget("");
    resetScmOps();
    discardFile.reset();
  }, [session?.id, base]);

  if (!session || !target) {
    return (
      <div className="panel right">
        <div className="panel-header">{t("rightPanel.header")}</div>
        <div className="panel-body">
          <div className="empty">{t("rightPanel.empty")}</div>
        </div>
      </div>
    );
  }

  return (
    <div className="panel right">
      <div className="panel-header">{t("rightPanel.header")}</div>
      {/* The whole panel is the drop target, not just the button's row: a
          6px-tall strip is a miserable thing to aim a dragged file at. */}
      <div
        className={"panel-body details" + (dropping ? " dropping" : "")}
        onDragEnter={onDragEnter}
        onDragLeave={onDragLeave}
        onDragOver={onDragOver}
        onDrop={onDrop}
      >
        {dropping && <div className="drop-hint">{t("rightPanel.upload.dropHint")}</div>}
        {!isPhone && (
          <>
            <button
              className="btn vscode-btn"
              disabled={vscode.phase === "launching" || !vscodeCanReach}
              onClick={continueInVscode}
              title={
                vscodeCanReach
                  ? t("rightPanel.vscode.title")
                  : t("rightPanel.vscode.relayUnavailableTitle")
              }
            >
              {vscode.phase === "launching"
                ? t("rightPanel.vscode.opening")
                : t("rightPanel.vscode.button")}
            </button>
            {!vscodeCanReach && (
              <div className="dim small">{t("rightPanel.vscode.relayUnavailable")}</div>
            )}
            {vscode.phase === "opened" && (
              <div className="dim small">
                {vscode.launch.kind === "remote-ssh"
                  ? t("rightPanel.vscode.openingRemote", { dest: vscode.launch.sshDest })
                  : t("rightPanel.vscode.openingLocal")}
              </div>
            )}
            {vscode.phase === "not-installed" && (
              <div className="vscode-fallback">
                <div>{t("rightPanel.vscode.didntOpen")}</div>
                <a
                  className="btn tiny"
                  href="https://code.visualstudio.com/download"
                  target="_blank"
                  rel="noreferrer"
                >
                  {t("rightPanel.vscode.download")}
                </a>
                {vscode.launch.kind === "remote-ssh" && (
                  <div className="dim small">
                    {t("rightPanel.vscode.remoteSshHint", { dest: vscode.launch.sshDest })}
                  </div>
                )}
                {vscode.launch.cliCommand && (
                  <>
                    <div className="dim small">{t("rightPanel.vscode.cliHint")}</div>
                    <div className="cli-row">
                      <code>{vscode.launch.cliCommand}</code>
                      <button
                        className="btn tiny"
                        onClick={() => copyCli(vscode.launch.cliCommand!)}
                      >
                        {copied ? t("common.copied") : t("common.copy")}
                      </button>
                    </div>
                  </>
                )}
              </div>
            )}
            {vscode.phase === "error" && <div className="error">{vscode.message}</div>}
          </>
        )}

        {session.risky && (
          <div className="risk-banner" title={t("rightPanel.riskBannerTitle")}>
            {t("rightPanel.riskBanner")}
          </div>
        )}

        <Field label={t("rightPanel.fieldAgent")} value={session.agent_plugin_id} />
        <Field label={t("rightPanel.fieldStatus")} value={statusLabel(session.status)} />
        {/* Keyed by session so every session's command starts folded again. */}
        <FoldedField
          key={session.id}
          label={t("rightPanel.fieldCommand")}
          value={[session.command, ...session.args].join(" ")}
        />
        <Field label={t("rightPanel.fieldDirectory")} value={session.working_directory} mono />
        {/* Sits directly under the path it writes into, so "where does this go?"
            is answered by the layout rather than by the help text. */}
        <div className="upload-box">
          <div className="upload-row">
            <button
              className="btn tiny upload-button"
              disabled={uploadBusy}
              onClick={() => fileInputRef.current?.click()}
              title={t("rightPanel.upload.title")}
            >
              <svg
                className="upload-icon"
                viewBox="0 0 16 16"
                fill="none"
                aria-hidden="true"
                focusable="false"
              >
                <path d="M8 10V2M8 2 4.75 5.25M8 2l3.25 3.25" />
                <path d="M3 9.5V12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2V9.5" />
              </svg>
              <span>{t("rightPanel.upload.button")}</span>
            </button>
            {/* There is no drag-and-drop on a phone, so don't offer it there. */}
            {!isPhone && <span className="dim small">{t("rightPanel.upload.hint")}</span>}
          </div>
          {/* No `accept` — any file type is worth handing an agent, bounded by
              size alone; `multiple` because collecting a few files at once is the
              normal case for this action. */}
          <input
            ref={fileInputRef}
            type="file"
            multiple
            hidden
            onChange={(e) => {
              void uploadFiles(Array.from(e.target.files ?? []));
              e.target.value = ""; // let the same file be picked again next time
            }}
          />
          {upload.phase === "busy" && (
            <div className="dim small upload-result">
              <UploadProgress label={upload.message} fraction={upload.fraction} />
            </div>
          )}
          {uploaded.length > 0 && (
            <div className="dim small upload-result">
              {t("rightPanel.upload.done", { count: uploaded.length })}
              {uploaded.map((file) => {
                const label = t("rightPanel.upload.remove", { path: file.relative_path });
                return (
                  <div className="uploaded-file" key={file.filename}>
                    <span className="mono">{file.relative_path}</span>
                    <button
                      className="icon-btn discard-file-btn"
                      disabled={uploadBusy || scmBusy}
                      title={label}
                      aria-label={label}
                      onClick={() => void removeUpload(file)}
                    >
                      ×
                    </button>
                  </div>
                );
              })}
            </div>
          )}
          {upload.phase === "error" && <div className="error upload-result">{upload.message}</div>}
        </div>
        {instance && (
          <>
            <Field
              label={t("rightPanel.fieldWorkspaceInstance")}
              value={`${isolationLabel(instance.isolation)}${
                instance.branch ? ` · ${instance.branch}` : ""
              }${instance.status === "released" ? ` · ${instanceStatusLabel(instance.status)}` : ""}`}
            />
            {instance.isolation === "worktree" && instance.status !== "released" && terminal && (
              <div className="instance-actions">
                <button
                  className="btn tiny"
                  disabled={cleanup.isPending}
                  onClick={() => cleanup.mutate(false)}
                >
                  {t("rightPanel.cleanupWorktree")}
                </button>
                <button
                  className="btn tiny"
                  disabled={cleanup.isPending}
                  onClick={() => cleanup.mutate(true)}
                >
                  {t("rightPanel.force")}
                </button>
              </div>
            )}
            {cleanup.error && <div className="error">{String(cleanup.error)}</div>}
          </>
        )}
        {/* The forum belongs to the workspace, not to this session's instance:
            every session in the workspace opens the same one. */}
        {workspaceId && target && (
          <div className="forum-entry">
            <button
              className={"icon-btn forum-btn" + (forumHasNew ? " has-new" : "")}
              onClick={() => openForum(null)}
              title={t(forumHasNew ? "forum.buttonTitleNew" : "forum.buttonTitle")}
              aria-label={t(forumHasNew ? "forum.buttonTitleNew" : "forum.buttonTitle")}
            >
              <ForumIcon />
            </button>
            <button className="forum-entry-label" onClick={() => openForum(null)}>
              {t("forum.button")}
              {forum && (
                <span className="dim">
                  {" · "}
                  {t("forum.topics", { count: forum.threads.length })}
                </span>
              )}
              {forumHasNew && <span className="forum-new">{t("forum.newPosts")}</span>}
            </button>
          </div>
        )}
        {workspaceId && target && (
          <CopilotEntry target={target} session={session} onOpenTopic={openForum} />
        )}
        {forumOpen && workspaceId && target && (
          <ForumModal
            target={target}
            workspaceId={workspaceId}
            sessionId={session.id}
            initialThread={forumTopic ?? undefined}
            onClose={() => setForumOpen(false)}
          />
        )}
        {session.exit_code !== null && (
          <Field label={t("rightPanel.fieldExitCode")} value={String(session.exit_code)} />
        )}
        {session.attention_state !== "none" && (
          <Field
            label={t("rightPanel.fieldAttention")}
            value={`${attentionLabel(session.attention_state)}${
              session.attention_reason ? ` — ${session.attention_reason}` : ""
            }`}
          />
        )}

        {summary && (
          <>
            <div className="section-title">{t("rightPanel.summaryHeader")}</div>
            <Field label={t("rightPanel.fieldExit")} value={summary.exit_status} />
            <Field
              label={t("rightPanel.fieldDuration")}
              value={t("rightPanel.seconds", {
                count: Math.round(summary.duration_ms / 100) / 10,
              })}
            />
            <Field
              label={t("rightPanel.fieldEventRange")}
              value={`${summary.terminal_event_start}–${summary.terminal_event_end}`}
            />
          </>
        )}

        <div className="section-title with-branch">
          <span>{t("rightPanel.scmHeader")}</span>
          {scm?.is_repo && (
            <span className="branch-controls">
              <span className="branch-pill mono">
                {scm.detached && recordedBranch
                  ? t("rightPanel.detachedFrom", { branch: recordedBranch })
                  : scm.detached
                    ? t("rightPanel.detached")
                    : scm.branch}
                {scm.head ? ` · ${scm.head}` : ""}
              </span>
              {canToggleBranchAttachment && (
                <button
                  className="icon-btn branch-attachment-btn"
                  disabled={scmBusy}
                  onClick={() => startBranchAttachment(!branchIsAttached)}
                  title={t(
                    branchIsAttached
                      ? "rightPanel.detachBranchTitle"
                      : "rightPanel.attachBranchTitle",
                    { branch: recordedBranch },
                  )}
                  aria-label={t(
                    branchIsAttached
                      ? "rightPanel.detachBranchTitle"
                      : "rightPanel.attachBranchTitle",
                    { branch: recordedBranch },
                  )}
                >
                  <span
                    className={`action-icon action-icon-git-${
                      branchIsAttached ? "detach" : "attach"
                    }`}
                    aria-hidden="true"
                  />
                </button>
              )}
            </span>
          )}
        </div>

        {scm?.is_repo && (scm.remotes.length > 0 || scm.base) && (
          <div className="scm-refs">
            {scm.remotes.map((r) => {
              const ref = `${r.remote}/${r.branch}`;
              return (
                <div className="scm-ref" key={r.remote}>
                  <span
                    className={"ref-tag" + (r.upstream ? " upstream" : "")}
                    title={t("rightPanel.remoteTitle", { ref })}
                  >
                    {r.remote}
                  </span>
                  <span className="mono ref-hash">{r.head}</span>
                  {/* The remote-side name, but only when it isn't the local one —
                      an upstream may track a differently-named branch. */}
                  <span className="ref-note dim">{r.branch === scm.branch ? "" : r.branch}</span>
                  <span className="ref-counts">
                    {r.ahead > 0 && (
                      <span
                        className="ref-count ahead"
                        title={t("rightPanel.remoteAhead", { count: r.ahead, ref })}
                      >
                        ↑{r.ahead}
                      </span>
                    )}
                    {r.behind > 0 && (
                      <span
                        className="ref-count behind"
                        title={t("rightPanel.remoteBehind", { count: r.behind, ref })}
                      >
                        ↓{r.behind}
                      </span>
                    )}
                  </span>
                </div>
              );
            })}

            {scm.base && (
              <div className="scm-ref">
                <span
                  className="ref-tag base"
                  title={t(
                    scm.base.kind === "spawned"
                      ? "rightPanel.baseSpawnedTitle"
                      : "rightPanel.baseRebasedTitle",
                    { branch: scm.branch },
                  )}
                >
                  {t("rightPanel.baseTag")}
                </span>
                <span className="mono ref-hash">{scm.base.short}</span>
                {/* Name the base by a ref that still points at it — "master" says
                    far more than a hash. Once they've all moved on, the commit's
                    own subject is what's left to identify it by. */}
                <span
                  className="ref-note dim"
                  title={scm.base.refs.join(", ") || scm.base.subject}
                >
                  {t(
                    scm.base.kind === "spawned"
                      ? "rightPanel.baseSpawnedFrom"
                      : "rightPanel.baseRebasedOnto",
                    { ref: scm.base.refs[0] || scm.base.subject },
                  )}
                </span>
                {scm.base.ahead > 0 && (
                  <span className="ref-counts">
                    <span
                      className="ref-count ahead"
                      title={t("rightPanel.baseAhead", { count: scm.base.ahead })}
                    >
                      +{scm.base.ahead}
                    </span>
                  </span>
                )}
              </div>
            )}
          </div>
        )}

        {!scm?.is_repo && (
          <div className="dim small">{t("rightPanel.notRepo", { cmd: "git init" })}</div>
        )}

        {scm?.is_repo && scm.changed_files.length === 0 && (
          <div className="dim small">{t("rightPanel.treeClean")}</div>
        )}

        {/* A big changeset would otherwise push the history and its actions far
            below the fold, so the list scrolls within its own bounded box. */}
        {scm?.is_repo && scm.changed_files.length > 0 && (
          <div className="changed-files">
            {scm.changed_files.map((f) => (
              <div
                key={f.path}
                className="changed-file"
                onClick={() => setDiffTarget({ file: f, mode: "diff" })}
                title={t("rightPanel.viewDiff")}
              >
                <span
                  className="change-badge"
                  style={{ color: STATUS_COLOR[f.status] ?? "#c7d0e0" }}
                >
                  {f.status}
                </span>
                <span className="mono change-path">{shortPath(f.path)}</span>
                {f.staged && <span className="staged-dot" title={t("rightPanel.staged")} />}
                <FileViewActions
                  onOpen={(mode) => setDiffTarget({ file: f, mode })}
                  onDiscard={() => {
                    discardFile.reset();
                    if (confirm(t("rightPanel.confirmDiscard", { path: f.path }))) {
                      discardFile.mutate(f.path);
                    }
                  }}
                  discardDisabled={scmBusy}
                />
              </div>
            ))}
            {/* The daemon caps the list (tracked changes first), so a worktree
                full of untracked outputs can't flood every poll. */}
            {(scm.changed_files_total ?? 0) > scm.changed_files.length && (
              <div className="changed-files-more dim small">
                {t("rightPanel.moreChangedFiles", {
                  count: scm.changed_files_total! - scm.changed_files.length,
                  total: scm.changed_files_total!,
                })}
              </div>
            )}
          </div>
        )}

        {discardFile.error && (
          <ScmOpNotice
            status="error"
            title={t("rightPanel.discardFailed")}
            summary={scmErrorSummary(discardFile.error)}
            details={scmErrorDetails(discardFile.error)}
            onDismiss={discardFile.reset}
          />
        )}

        {scm?.is_repo && (
          <>
            <div className="section-title with-actions">
              <span>{t("rightPanel.historyHeader")}</span>
              <span className="scm-actions">
                {!scm.detached && (
                  <button
                    className="icon-btn"
                    disabled={
                      !preparePrompt || scmBusy || scm.changed_files.length === 0
                    }
                    onClick={() => preparePrompt?.()("commit the changes")}
                    title={t("rightPanel.commitTitle")}
                    aria-label={t("rightPanel.commitTitle")}
                  >
                    <span className="action-icon action-icon-git-commit" aria-hidden="true" />
                  </button>
                )}
                {/* Fetch only reads the remotes, so unlike the rest it is just as
                    valid on a detached HEAD as on a branch. */}
                <button
                  className="icon-btn"
                  disabled={scmBusy}
                  onClick={startFetch}
                  title={t("rightPanel.fetchTitle")}
                  aria-label={t("rightPanel.fetchTitle")}
                >
                  <span className="action-icon action-icon-git-fetch" aria-hidden="true" />
                </button>
                {!scm.detached && (
                  <>
                    <button
                      className="icon-btn"
                      disabled={scmBusy}
                      onClick={startPull}
                      title={t("rightPanel.pullTitle")}
                      aria-label={t("rightPanel.pullTitle")}
                    >
                      <span className="action-icon action-icon-git-pull" aria-hidden="true" />
                    </button>
                    <button
                      className="icon-btn"
                      disabled={scmBusy}
                      onClick={startPush}
                      title={t("rightPanel.pushTitle")}
                      aria-label={t("rightPanel.pushTitle")}
                    >
                      <span className="action-icon action-icon-git-push" aria-hidden="true" />
                    </button>
                    <button
                      className={"icon-btn" + (rebaseOpen ? " active" : "")}
                      disabled={scmBusy}
                      onClick={() => {
                        setMergeOpen(false);
                        setRebaseOpen((o) => !o);
                      }}
                      title={t("rightPanel.rebaseTitle")}
                      aria-label={t("rightPanel.rebaseTitle")}
                    >
                      <span className="action-icon action-icon-git-rebase" aria-hidden="true" />
                    </button>
                    <button
                      className={"icon-btn" + (mergeOpen ? " active" : "")}
                      disabled={scmBusy}
                      onClick={() => {
                        setRebaseOpen(false);
                        setMergeOpen((o) => !o);
                      }}
                      title={t("rightPanel.mergeTitle")}
                      aria-label={t("rightPanel.mergeTitle")}
                    >
                      <span className="action-icon action-icon-git-merge" aria-hidden="true" />
                    </button>
                  </>
                )}
              </span>
            </div>

            {rebaseOpen && !scm.detached && (
              <div className="rebase-picker">
                <div className="rebase-picker-label">
                  {t("rightPanel.rebaseOnto", { branch: scm.branch })}
                </div>
                {(() => {
                  const candidates = branchList
                    ? branchList.branches.filter((b) => b !== branchList.head)
                    : [];
                  if (branchesError) {
                    return <div className="error">{String(branchesError)}</div>;
                  }
                  if (!branchList) {
                    return <div className="dim small">{t("rightPanel.loadingBranches")}</div>;
                  }
                  if (candidates.length === 0) {
                    return <div className="dim small">{t("rightPanel.noOtherBranches")}</div>;
                  }
                  return (
                    <div className="rebase-picker-row">
                      <select
                        className="rebase-select mono"
                        value={rebaseOnto}
                        disabled={scmBusy}
                        onChange={(e) => setRebaseOnto(e.target.value)}
                      >
                        <option value="" disabled>
                          {t("rightPanel.rebaseSelectPlaceholder")}
                        </option>
                        {candidates.map((b) => (
                          <option key={b} value={b}>
                            {b}
                          </option>
                        ))}
                      </select>
                      <button
                        className="btn tiny"
                        disabled={!rebaseOnto || scmBusy}
                        onClick={() => startRebase(rebaseOnto)}
                      >
                        {rebase.isPending
                          ? t("rightPanel.scmRunning")
                          : t("rightPanel.rebaseConfirm")}
                      </button>
                    </div>
                  );
                })()}
              </div>
            )}

            {mergeOpen && !scm.detached && (
              <div className="rebase-picker">
                <div className="rebase-picker-label">
                  {t("rightPanel.mergeInto", { branch: scm.branch })}
                </div>
                {(() => {
                  const candidates = branchList
                    ? branchList.branches.filter((b) => b !== branchList.head)
                    : [];
                  if (branchesError) {
                    return <div className="error">{String(branchesError)}</div>;
                  }
                  if (!branchList) {
                    return <div className="dim small">{t("rightPanel.loadingBranches")}</div>;
                  }
                  if (candidates.length === 0) {
                    return <div className="dim small">{t("rightPanel.noMergeBranches")}</div>;
                  }
                  return (
                    <div className="rebase-picker-row">
                      <select
                        className="rebase-select mono"
                        value={mergeTarget}
                        disabled={scmBusy}
                        onChange={(e) => setMergeTarget(e.target.value)}
                      >
                        <option value="" disabled>
                          {t("rightPanel.mergeSelectPlaceholder")}
                        </option>
                        {candidates.map((b) => (
                          <option key={b} value={b}>
                            {b}
                          </option>
                        ))}
                      </select>
                      <button
                        className="btn tiny"
                        disabled={!mergeTarget || scmBusy}
                        onClick={() => startMerge(mergeTarget)}
                      >
                        {merge.isPending
                          ? t("rightPanel.scmRunning")
                          : t("rightPanel.mergeConfirm")}
                      </button>
                    </div>
                  );
                })()}
              </div>
            )}

            {scmBusy && (
              <div className="dim small">{t("rightPanel.scmRunning")}</div>
            )}
            {fetchRemotes.error && (
              <ScmOpNotice
                status="error"
                title={t("rightPanel.fetchFailed")}
                summary={scmErrorSummary(fetchRemotes.error)}
                details={scmErrorDetails(fetchRemotes.error)}
                onDismiss={fetchRemotes.reset}
              />
            )}
            {pull.error && (
              <ScmOpNotice
                status="error"
                title={t("rightPanel.pullFailed")}
                summary={scmErrorSummary(pull.error)}
                details={scmErrorDetails(pull.error)}
                onDismiss={pull.reset}
              />
            )}
            {push.error && (
              <ScmOpNotice
                status="error"
                title={t("rightPanel.pushFailed")}
                summary={scmErrorSummary(push.error)}
                details={scmErrorDetails(push.error)}
                onDismiss={push.reset}
              />
            )}
            {rebase.error && (
              <ScmOpNotice
                status="error"
                title={t("rightPanel.rebaseFailed")}
                summary={
                  (rebase.error as { status?: number }).status === 409
                    ? t(
                        (rebase.error as ConflictError).promptSubmitted
                          ? "rightPanel.rebaseConflictSummary"
                          : "rightPanel.conflictManualSummary",
                      )
                    : scmErrorSummary(rebase.error)
                }
                details={scmErrorDetails(rebase.error)}
                onDismiss={rebase.reset}
              />
            )}
            {merge.error && (
              <ScmOpNotice
                status="error"
                title={t("rightPanel.mergeFailed")}
                summary={
                  (merge.error as { status?: number }).status === 409
                    ? t(
                        (merge.error as ConflictError).promptSubmitted
                          ? "rightPanel.mergeConflictSummary"
                          : "rightPanel.conflictManualSummary",
                      )
                    : scmErrorSummary(merge.error)
                }
                details={scmErrorDetails(merge.error)}
                onDismiss={merge.reset}
              />
            )}
            {branchAttachment.error && (
              <ScmOpNotice
                status="error"
                title={t(
                  branchAttachment.variables
                    ? "rightPanel.attachBranchFailed"
                    : "rightPanel.detachBranchFailed",
                )}
                summary={scmErrorSummary(branchAttachment.error)}
                details={scmErrorDetails(branchAttachment.error)}
                onDismiss={branchAttachment.reset}
              />
            )}
            {/* A fetch that found nothing new succeeds with *empty* output, so the
                truthiness check the other ops use would swallow the result. */}
            {fetchRemotes.data !== undefined && (
              <ScmOpNotice
                status="success"
                title={t("rightPanel.fetchComplete")}
                summary={
                  fetchRemotes.data.trim()
                    ? t("rightPanel.fetchSuccess")
                    : t("rightPanel.fetchUpToDate")
                }
                details={fetchRemotes.data}
                onDismiss={fetchRemotes.reset}
              />
            )}
            {pull.data && (
              <ScmOpNotice
                status="success"
                title={t("rightPanel.pullComplete")}
                summary={
                  pull.data.toLowerCase().includes("already up to date")
                    ? t("rightPanel.pullUpToDate", {
                        branch: scm.branch ?? t("rightPanel.currentBranch"),
                      })
                    : t("rightPanel.pullSuccess", {
                        branch: scm.branch ?? t("rightPanel.currentBranch"),
                      })
                }
                details={pull.data}
                onDismiss={pull.reset}
              />
            )}
            {push.data && (
              <ScmOpNotice
                status="success"
                title={t("rightPanel.pushComplete")}
                summary={
                  push.data.toLowerCase().includes("up-to-date") ||
                  push.data.toLowerCase().includes("up to date")
                    ? t("rightPanel.pushUpToDate", {
                        branch: scm.branch ?? t("rightPanel.currentBranch"),
                      })
                    : t("rightPanel.pushSuccess", {
                        branch: scm.branch ?? t("rightPanel.currentBranch"),
                      })
                }
                details={push.data}
                onDismiss={push.reset}
              />
            )}
            {rebase.data &&
              (rebase.data.uncommitted?.state === "conflicted" ? (
                <ScmOpNotice
                  status="error"
                  title={t("rightPanel.rebaseRestoreConflictTitle")}
                  summary={
                    rebase.data.promptSubmitted
                      ? t("rightPanel.restoreConflictSummary", {
                          count: rebase.data.uncommitted.files.length,
                        })
                      : t("rightPanel.restoreConflictManualSummary", {
                          count: rebase.data.uncommitted.files.length,
                          stash: rebase.data.uncommitted.stash.slice(0, 12),
                        })
                  }
                  details={[
                    t("rightPanel.restoreConflictFiles"),
                    ...rebase.data.uncommitted.files,
                    "",
                    t("rightPanel.restoreConflictSavedAt", {
                      stash: rebase.data.uncommitted.stash,
                      ref: rebase.data.uncommitted.stash_ref,
                    }),
                    "",
                    rebase.data.output,
                  ].join("\n")}
                  onDismiss={rebase.reset}
                />
              ) : (
                <ScmOpNotice
                  status="success"
                  title={t("rightPanel.rebaseComplete")}
                  summary={
                    rebase.data.output.toLowerCase().includes("up to date")
                      ? t("rightPanel.rebaseUpToDate", {
                          branch: scm.branch ?? t("rightPanel.currentBranch"),
                          target: rebase.variables,
                        })
                      : t(
                          rebase.data.uncommitted?.state === "restored"
                            ? "rightPanel.rebaseSuccessRestored"
                            : "rightPanel.rebaseSuccess",
                          {
                            branch: scm.branch ?? t("rightPanel.currentBranch"),
                            target: rebase.variables,
                          },
                        )
                  }
                  details={rebase.data.output}
                  onDismiss={rebase.reset}
                />
              ))}
            {merge.data && (
              <ScmOpNotice
                status="success"
                title={t("rightPanel.mergeComplete")}
                summary={t(
                  merge.data.uncommitted?.state === "left_in_place"
                    ? "rightPanel.mergeSuccessLeftInPlace"
                    : "rightPanel.mergeSuccess",
                  {
                    branch: scm.branch ?? t("rightPanel.currentBranch"),
                    target: merge.variables,
                  },
                )}
                details={merge.data.output}
                onDismiss={merge.reset}
              />
            )}
            {branchAttachment.data && (
              <ScmOpNotice
                status="success"
                title={t(
                  branchAttachment.variables
                    ? "rightPanel.attachBranchComplete"
                    : "rightPanel.detachBranchComplete",
                )}
                summary={t(
                  branchAttachment.variables
                    ? "rightPanel.attachBranchSuccess"
                    : "rightPanel.detachBranchSuccess",
                  { branch: branchAttachment.data },
                )}
                details=""
                onDismiss={branchAttachment.reset}
              />
            )}

            {commits && commits.length > 0 ? (
              <CommitGraph
                commits={commits}
                head={scm.head}
                base={scm.base}
                onSelect={setCommitTarget}
              />
            ) : (
              <div className="dim small">
                {commits ? t("rightPanel.noCommits") : t("rightPanel.loadingHistory")}
              </div>
            )}
          </>
        )}
      </div>

      {diffTarget && (
        <DiffModal
          target={target}
          sessionId={session.id}
          path={diffTarget.file.path}
          untracked={diffTarget.file.untracked}
          mode={diffTarget.mode}
          onClose={() => setDiffTarget(null)}
        />
      )}

      {commitTarget && (
        <CommitModal
          target={target}
          sessionId={session.id}
          hash={commitTarget}
          onClose={() => setCommitTarget(null)}
        />
      )}
    </div>
  );
}

/**
 * Simplified single-lane commit graph for the MVP (per the architecture doc's
 * "closest history model"): a vertical rail with one dot per commit, newest at
 * the top. Merge commits (>1 parent) get a hollow dot; the HEAD commit is
 * highlighted and the branch's base commit is tagged.
 */
function CommitGraph({
  commits,
  head,
  base,
  onSelect,
}: {
  commits: Commit[];
  head: string | null;
  base: BaseCommit | null;
  onSelect: (hash: string) => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="commit-graph">
      {commits.map((c, i) => {
        const merge = c.parents.length > 1;
        const isHead = !!head && c.short === head;
        const isBase = !!base && c.hash === base.hash;
        return (
          <div
            className="commit-row"
            key={c.hash}
            title={t("rightPanel.viewCommit")}
            onClick={() => onSelect(c.hash)}
          >
            <div
              className={
                "commit-rail" +
                (i === 0 ? " first" : "") +
                (i === commits.length - 1 ? " last" : "")
              }
            >
              <span className={"commit-dot" + (merge ? " merge" : "") + (isHead ? " head" : "")} />
            </div>
            <div className="commit-body">
              <div className="commit-subject">
                {c.subject || t("rightPanel.noMessage")}
                {isHead && <span className="head-pill">HEAD</span>}
                {isBase && <span className="base-pill">{t("rightPanel.baseTag")}</span>}
              </div>
              <div className="commit-meta">
                <span className="mono">{c.short}</span>
                <span className="dim"> · {c.author} · {relTime(c.timestamp * 1000)}</span>
              </div>
            </div>
          </div>
        );
      })}
    </div>
  );
}

/**
 * Compact source-control outcome with raw Git output available on demand. These
 * notices linger until the next operation/session or until explicitly dismissed.
 */
function ScmOpNotice({
  status,
  title,
  summary,
  details,
  onDismiss,
}: {
  status: "success" | "error";
  title: string;
  summary: string;
  details: string;
  onDismiss: () => void;
}) {
  const { t } = useTranslation();
  const trimmedDetails = details.trim();
  const showDetails = trimmedDetails.length > 0 && trimmedDetails !== summary.trim();
  return (
    <div
      className={`scm-op-notice scm-op-${status}`}
      role={status === "error" ? "alert" : "status"}
      aria-live={status === "error" ? "assertive" : "polite"}
    >
      <span className="scm-op-status" aria-hidden="true">
        {status === "success" ? "✓" : "!"}
      </span>
      <div className="scm-op-copy">
        <div className="scm-op-title">{title}</div>
        <div className="scm-op-summary">{summary}</div>
        {showDetails && (
          <details className="scm-op-details">
            <summary>{t("rightPanel.showGitDetails")}</summary>
            <pre>{trimmedDetails}</pre>
          </details>
        )}
      </div>
      <button
        className="scm-op-dismiss"
        onClick={onDismiss}
        title={t("common.dismiss")}
        aria-label={t("common.dismiss")}
      >
        ×
      </button>
    </div>
  );
}

function scmErrorDetails(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Keep the actionable first line visible; the complete command output stays expandable. */
function scmErrorSummary(error: unknown): string {
  const details = scmErrorDetails(error).trim();
  const firstLine = details.split(/\r?\n/, 1)[0] || details;
  return firstLine.length > 180 ? `${firstLine.slice(0, 177)}…` : firstLine;
}

function Field({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <div className="field">
      <div className="field-label">{label}</div>
      <div className={"field-value" + (mono ? " mono" : "")}>{value}</div>
    </div>
  );
}

/** A monospace field that starts folded to a one-line preview. The launch
 *  command can carry a whole appended system prompt, which would otherwise
 *  push everything below it off the panel. The full text sits outside the
 *  <summary>, so it can be selected without folding it again. */
function FoldedField({ label, value }: { label: string; value: string }) {
  return (
    <details className="field folded-field">
      <summary>
        <span className="field-label">
          <span className="chevron" aria-hidden="true" />
          {label}
        </span>
        <span className="field-value mono folded-field-preview">{value}</span>
      </summary>
      <div className="field-value mono folded-field-full">{value}</div>
    </details>
  );
}
