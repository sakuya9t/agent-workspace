import { useEffect, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api } from "../api";
import { daemonLabel, localTarget, targetOf, useConnStore } from "../connectionStore";
import { useUiStore } from "../store";
import { DirectoryPicker } from "./DirectoryPicker";

type Mode = "existing" | "clone";

/**
 * Makes a workspace on a specific daemon: either registers a directory that is
 * already there, or clones a remote repository into a new folder and registers
 * that.
 */
export function NewWorkspaceDialog() {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const show = useUiStore((s) => s.showNewWorkspace);
  const setShow = useUiStore((s) => s.setShowNewWorkspace);
  const daemonId = useUiStore((s) => s.newWorkspaceDaemonId);
  const daemons = useConnStore((s) => s.daemons);

  const [mode, setMode] = useState<Mode>("existing");
  const [name, setName] = useState("");
  const [path, setPath] = useState("");
  const [url, setUrl] = useState("");
  const [parent, setParent] = useState("");
  const [folder, setFolder] = useState("");
  // Which path field the open directory picker fills, if one is open.
  const [picking, setPicking] = useState<"root" | "parent" | null>(null);

  const daemon = daemons.find((d) => d.id === daemonId) ?? daemons[0];
  const conn = daemon ? targetOf(daemon) : localTarget();
  const label = daemon && daemonLabel(daemon);

  const done = () => {
    qc.invalidateQueries({ queryKey: ["workspaces", conn.baseUrl] });
    qc.invalidateQueries({ queryKey: ["daemon"] });
    setShow(false);
  };

  const register = useMutation({
    mutationFn: () =>
      api.addWorkspace(conn, name.trim() || dirLabel(path.trim()), path.trim()),
    onSuccess: done,
  });

  // The folder the clone lands in: typed, or the one git would pick.
  const cloneFolder = folder.trim() || repoDirName(url);
  const clone = useMutation({
    mutationFn: () =>
      api.cloneWorkspace(conn, {
        url: url.trim(),
        parent: parent.trim(),
        folder: cloneFolder,
        name: name.trim(),
      }),
    onSuccess: done,
  });

  const { reset: resetRegister } = register;
  const { reset: resetClone } = clone;
  useEffect(() => {
    if (!show) return;
    setMode("existing");
    setName("");
    setPath("");
    setUrl("");
    setParent("");
    setFolder("");
    resetRegister();
    resetClone();
  }, [show, daemonId, resetRegister, resetClone]);

  if (!show) return null;

  const pending = register.isPending || clone.isPending;
  const error = mode === "existing" ? register.error : clone.error;
  const namePlaceholder =
    (mode === "existing" ? dirLabel(path.trim()) : cloneFolder) ||
    t("newWorkspace.namePlaceholder");
  const canSubmit = mode === "existing" ? !!path.trim() : !!url.trim() && !!cloneFolder;

  return (
    // A clone can take a while: don't let a stray click lose its result.
    <div className="modal-backdrop" onClick={() => !pending && setShow(false)}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-title">{t("newWorkspace.title", { daemon: label })}</div>

        <div className="seg">
          <button
            className={"seg-btn" + (mode === "existing" ? " on" : "")}
            disabled={pending}
            onClick={() => setMode("existing")}
          >
            {t("newWorkspace.segExisting")}
          </button>
          <button
            className={"seg-btn" + (mode === "clone" ? " on" : "")}
            disabled={pending}
            onClick={() => setMode("clone")}
          >
            {t("newWorkspace.segClone")}
          </button>
        </div>

        {mode === "existing" ? (
          <>
            <label className="form-label">{t("newWorkspace.rootLabel", { daemon: label })}</label>
            <div className="path-row">
              <input
                className="input mono"
                placeholder={t("newWorkspace.pathPlaceholder")}
                value={path}
                onChange={(e) => setPath(e.target.value)}
              />
              <button className="btn" onClick={() => setPicking("root")}>
                {t("common.browse")}
              </button>
            </div>
          </>
        ) : (
          <>
            <label className="form-label">{t("newWorkspace.urlLabel")}</label>
            <input
              className="input mono"
              placeholder={t("newWorkspace.urlPlaceholder")}
              value={url}
              autoFocus
              onChange={(e) => setUrl(e.target.value)}
            />

            <label className="form-label">
              {t("newWorkspace.parentLabel", { daemon: label })}
            </label>
            <div className="path-row">
              <input
                className="input mono"
                placeholder={t("newWorkspace.parentPlaceholder")}
                value={parent}
                onChange={(e) => setParent(e.target.value)}
              />
              <button className="btn" onClick={() => setPicking("parent")}>
                {t("common.browse")}
              </button>
            </div>

            <label className="form-label">{t("newWorkspace.folderLabel")}</label>
            <input
              className="input mono"
              placeholder={repoDirName(url) || t("newWorkspace.folderPlaceholder")}
              value={folder}
              onChange={(e) => setFolder(e.target.value)}
            />
            {cloneFolder && (
              <div className="dim small clone-preview">
                {t("newWorkspace.clonePreview", {
                  path: joinPath(parent.trim() || "~", cloneFolder),
                })}
              </div>
            )}
          </>
        )}

        <label className="form-label">{t("newWorkspace.nameLabel")}</label>
        <input
          className="input"
          placeholder={namePlaceholder}
          value={name}
          onChange={(e) => setName(e.target.value)}
        />
        <div className="dim small">{t("newWorkspace.worktreeHint")}</div>
        {mode === "clone" && (
          <div className="dim small">{t("newWorkspace.cloneAuthHint", { daemon: label })}</div>
        )}

        {error && <div className="error">{String(error)}</div>}

        <div className="modal-actions">
          <button className="btn" onClick={() => setShow(false)}>
            {t("common.cancel")}
          </button>
          {mode === "existing" ? (
            <button
              className="btn primary"
              disabled={!canSubmit || pending}
              onClick={() => register.mutate()}
            >
              {register.isPending ? t("newWorkspace.creating") : t("newWorkspace.create")}
            </button>
          ) : (
            <button
              className="btn primary"
              disabled={!canSubmit || pending}
              onClick={() => clone.mutate()}
            >
              {clone.isPending ? t("newWorkspace.cloning") : t("newWorkspace.clone")}
            </button>
          )}
        </div>
      </div>

      {picking && (
        <DirectoryPicker
          target={conn}
          title={
            picking === "root"
              ? t("directoryPicker.selectWorkspaceRoot")
              : t("directoryPicker.selectCloneParent")
          }
          initialPath={picking === "root" ? path : parent}
          onPick={(p) => {
            if (picking === "root") setPath(p);
            else setParent(p);
            setPicking(null);
          }}
          onClose={() => setPicking(null)}
        />
      )}
    </div>
  );
}

/** Last path segment, used as the default workspace name. */
function dirLabel(p: string): string {
  const parts = p.split(/[/\\]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : "";
}

/**
 * The folder `git clone` would make for `url`: its last path component without
 * `.git`. Mirrors `repo_dir_name` in the daemon's workspace.rs, which applies
 * the same default when no folder is sent.
 */
function repoDirName(url: string): string {
  let u = url.trim().replace(/[/\\]+$/, "");
  if (u.endsWith(".git")) u = u.slice(0, -4);
  u = u.replace(/[/\\]+$/, "");
  const last = u.split(/[/\\:]/).pop() ?? "";
  return last === "." || last === ".." ? "" : last;
}

/** `parent` + `/` + `name`, using the separator the parent already uses. */
function joinPath(parent: string, name: string): string {
  const sep = parent.includes("\\") && !parent.includes("/") ? "\\" : "/";
  return parent.endsWith(sep) ? parent + name : parent + sep + name;
}
