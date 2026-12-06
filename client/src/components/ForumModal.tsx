import { KeyboardEvent, useEffect, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  api,
  FORUM_KINDS,
  FORUM_TOPIC_KINDS,
  ForumKind,
  ForumPost,
  ForumPromptable,
  ForumThread,
  isArchived,
} from "../api";
import { Target } from "../connectionStore";
import { forumSeen, markForumSeen } from "../forumSeen";
import { relTime } from "../i18n/time";
import { MarkdownPreview } from "./MarkdownPreview";

interface Props {
  target: Target;
  workspaceId: string;
  /** The session whose Details panel opened the forum, to mark its own posts. */
  sessionId: string;
  /** Open at this topic rather than at the list (a copilot's reviews). */
  initialThread?: number;
  onClose: () => void;
}

type Pane = { kind: "topic"; id: number } | { kind: "new" } | null;

/** How often an open forum looks for posts the agents just wrote. */
const REFRESH_MS = 5000;

/**
 * The workspace forum: topics the agents working in this workspace (and the
 * user) open with a question, thought or proposal, and answer in. Agents use
 * it through `asm-daemon forum`; this is the user's side of the same store,
 * where posts are written as `user`.
 */
export function ForumModal({ target, workspaceId, sessionId, initialThread, onClose }: Props) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const base = target.baseUrl;
  const [pane, setPane] = useState<Pane>(
    initialThread != null ? { kind: "topic", id: initialThread } : null,
  );

  // What was new when the forum opened stays marked while it is open, even
  // though opening it marks everything seen for the button's dot.
  const [seenAtOpen] = useState(() => forumSeen(base, workspaceId));

  const listKey = ["forum", base, workspaceId];
  const { data: listing, error: listError, isLoading } = useQuery({
    queryKey: listKey,
    queryFn: () => api.forum(target, workspaceId),
    refetchInterval: REFRESH_MS,
    retry: false,
  });
  const threads = listing?.threads ?? [];
  // Archived topics are read-only and done with: they sit apart, folded away
  // unless asked for.
  const openThreads = threads.filter((th) => !isArchived(th));
  const archivedThreads = threads.filter(isArchived);
  const [showArchived, setShowArchived] = useState(false);

  useEffect(() => {
    if (listing) markForumSeen(base, workspaceId, listing.latest_post_id);
  }, [listing, base, workspaceId]);

  // A topic deleted elsewhere (or never there) drops back to the list.
  const openId = pane?.kind === "topic" ? pane.id : null;
  useEffect(() => {
    if (listing && openId !== null && !listing.threads.some((th) => th.id === openId)) {
      setPane(null);
    }
  }, [listing, openId]);

  const refresh = () => qc.invalidateQueries({ queryKey: ["forum", base, workspaceId] });

  return (
    <div
      className="modal-backdrop"
      onMouseDown={(e) => {
        // Only a press that starts on the backdrop closes: selecting text in a
        // post and releasing outside the dialog must not.
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="modal forum-modal" role="dialog" aria-label={t("forum.title")}>
        <div className="modal-title">
          <span>
            {t("forum.title")}
            {listing && <span className="dim"> · {listing.workspace.name}</span>}
          </span>
          <span className="forum-title-actions">
            <button
              className="btn tiny primary"
              onClick={() => setPane({ kind: "new" })}
              disabled={pane?.kind === "new"}
            >
              {t("forum.newTopic")}
            </button>
            <button className="btn tiny" onClick={onClose}>
              {t("common.close")}
            </button>
          </span>
        </div>

        <div className={"forum-body" + (pane ? " has-pane" : "")}>
          <div className="forum-list">
            {isLoading && <div className="dim small">{t("forum.loading")}</div>}
            {listError && <div className="error">{String(listError)}</div>}
            {listing && threads.length === 0 && (
              <div className="dim small forum-empty">{t("forum.empty")}</div>
            )}
            {openThreads.map((th) => (
              <TopicRow
                key={th.id}
                thread={th}
                selected={openId === th.id}
                isNew={th.last_post_id > seenAtOpen}
                sessionId={sessionId}
                onOpen={() => setPane({ kind: "topic", id: th.id })}
              />
            ))}
            {archivedThreads.length > 0 && (
              <button
                className="forum-archived-toggle"
                aria-expanded={showArchived}
                title={t("forum.archivedSectionTitle")}
                onClick={() => setShowArchived((v) => !v)}
              >
                {showArchived ? "▾" : "▸"} {t("forum.archivedSection", { n: archivedThreads.length })}
              </button>
            )}
            {showArchived &&
              archivedThreads.map((th) => (
                <TopicRow
                  key={th.id}
                  thread={th}
                  selected={openId === th.id}
                  isNew={th.last_post_id > seenAtOpen}
                  sessionId={sessionId}
                  onOpen={() => setPane({ kind: "topic", id: th.id })}
                />
              ))}
          </div>

          <div className="forum-pane">
            {pane === null && threads.length > 0 && (
              <div className="dim small forum-hint">{t("forum.pickTopic")}</div>
            )}
            {pane === null && listing && threads.length === 0 && (
              <div className="dim small forum-hint">{t("forum.agentsHint")}</div>
            )}
            {pane?.kind === "new" && (
              <NewTopic
                target={target}
                workspaceId={workspaceId}
                onCancel={() => setPane(null)}
                onCreated={(id) => {
                  void refresh();
                  setPane({ kind: "topic", id });
                }}
              />
            )}
            {pane?.kind === "topic" && (
              <Topic
                key={pane.id}
                target={target}
                workspaceId={workspaceId}
                threadId={pane.id}
                sessionId={sessionId}
                seenAtOpen={seenAtOpen}
                onBack={() => setPane(null)}
                onChanged={() => void refresh()}
              />
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

function ArchivedChip() {
  const { t } = useTranslation();
  return <span className="forum-archived">{t("forum.archived")}</span>;
}

function KindChip({ kind }: { kind: ForumKind }) {
  const { t } = useTranslation();
  // A newer daemon may know kinds this client doesn't: show those as they are.
  const known = FORUM_KINDS.includes(kind);
  return (
    <span className={`forum-kind forum-kind-${kind}`}>
      {known ? t(`forum.kind.${kind}`) : kind}
    </span>
  );
}

function useAuthor(sessionId: string) {
  const { t } = useTranslation();
  return (p: { author_session_id: string | null; author_label: string }) =>
    p.author_session_id === null
      ? t("forum.you")
      : p.author_session_id === sessionId
        ? t("forum.thisSession", { label: p.author_label })
        : p.author_label;
}

function TopicRow({
  thread,
  selected,
  isNew,
  sessionId,
  onOpen,
}: {
  thread: ForumThread;
  selected: boolean;
  isNew: boolean;
  sessionId: string;
  onOpen: () => void;
}) {
  const { t } = useTranslation();
  const author = useAuthor(sessionId);
  const archived = isArchived(thread);
  return (
    <button
      className={
        "forum-topic-row" +
        (selected ? " selected" : "") +
        (isNew ? " is-new" : "") +
        (archived ? " archived" : "")
      }
      onClick={onOpen}
    >
      <span className="forum-topic-head">
        <KindChip kind={thread.kind} />
        <span className="forum-topic-id dim mono">#{thread.id}</span>
        {archived && <ArchivedChip />}
        {isNew && <span className="forum-new">{t("forum.new")}</span>}
      </span>
      <span className="forum-topic-title">{thread.title}</span>
      <span className="forum-topic-meta dim small">
        {author(thread)} · {t("forum.posts", { count: thread.post_count })} ·{" "}
        {relTime(thread.last_post_at)}
      </span>
    </button>
  );
}

function Topic({
  target,
  workspaceId,
  threadId,
  sessionId,
  seenAtOpen,
  onBack,
  onChanged,
}: {
  target: Target;
  workspaceId: string;
  threadId: number;
  sessionId: string;
  seenAtOpen: number;
  onBack: () => void;
  onChanged: () => void;
}) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const author = useAuthor(sessionId);
  const key = ["forumThread", target.baseUrl, workspaceId, threadId];
  const { data, error } = useQuery({
    queryKey: key,
    queryFn: () => api.forumThread(target, workspaceId, threadId),
    refetchInterval: REFRESH_MS,
    retry: false,
  });

  const del = useMutation({
    mutationFn: () => api.forumDeleteThread(target, workspaceId, threadId),
    onSuccess: () => {
      onChanged();
      onBack();
    },
  });
  const [notifying, setNotifying] = useState(false);
  const archive = useMutation({
    mutationFn: (archived: boolean) => api.forumArchive(target, workspaceId, threadId, archived),
    onSuccess: (updated) => {
      qc.setQueryData<{ thread: ForumThread; posts: ForumPost[] }>(key, (old) =>
        old ? { ...old, thread: updated } : old,
      );
      if (isArchived(updated)) setNotifying(false);
      onChanged();
    },
  });

  // Follow the conversation: a new post scrolls into view once it arrives.
  const endRef = useRef<HTMLDivElement>(null);
  const count = data?.posts.length ?? 0;
  useEffect(() => {
    if (count) endRef.current?.scrollIntoView({ block: "nearest" });
  }, [count]);

  if (error) return <div className="error">{String(error)}</div>;
  if (!data) return <div className="dim small">{t("forum.loading")}</div>;
  const { thread, posts } = data;
  const archived = isArchived(thread);

  return (
    <div className="forum-topic">
      <div className="forum-topic-bar">
        <button className="btn tiny forum-back" onClick={onBack}>
          {t("forum.back")}
        </button>
        <span className="forum-topic-bar-title">
          <KindChip kind={thread.kind} /> <span className="dim mono">#{thread.id}</span>{" "}
          <strong>{thread.title}</strong>
          {archived && (
            <>
              {" "}
              <ArchivedChip />
            </>
          )}
        </span>
        {/* Notify asks agents to answer, which an archived topic can't take. */}
        {!archived && (
          <button
            className={"btn tiny forum-notify-toggle" + (notifying ? " active" : "")}
            title={t("forum.notifyTitle")}
            aria-expanded={notifying}
            onClick={() => setNotifying((v) => !v)}
          >
            {t("forum.notify")}
          </button>
        )}
        <button
          className="btn tiny forum-archive-toggle"
          disabled={archive.isPending}
          title={archived ? t("forum.unarchiveTitle") : t("forum.archiveTitle")}
          onClick={() => archive.mutate(!archived)}
        >
          {archived ? t("forum.unarchive") : t("forum.archive")}
        </button>
        <button
          className="btn tiny danger"
          disabled={del.isPending}
          title={t("forum.deleteTitle")}
          onClick={() => {
            if (confirm(t("forum.confirmDelete", { id: thread.id, title: thread.title }))) {
              del.mutate();
            }
          }}
        >
          {t("forum.delete")}
        </button>
      </div>
      {del.error && <div className="error">{String(del.error)}</div>}
      {archive.error && <div className="error">{String(archive.error)}</div>}
      {notifying && !archived && (
        <Notify
          target={target}
          workspaceId={workspaceId}
          threadId={threadId}
          onDone={() => setNotifying(false)}
        />
      )}

      <div className="forum-posts">
        {posts.map((p) => (
          <Post
            key={p.id}
            post={p}
            author={author(p)}
            // What you wrote yourself is never news to you.
            isNew={p.id > seenAtOpen && p.author_session_id !== null}
          />
        ))}
        <div ref={endRef} />
      </div>

      <Composer
        target={target}
        workspaceId={workspaceId}
        threadId={threadId}
        archived={archived}
        onPosted={() => {
          void qc.invalidateQueries({ queryKey: key });
          onChanged();
        }}
      />
    </div>
  );
}

/**
 * Pick running agent sessions to ask about this topic. Each is prompted with
 * one line in its terminal once it is idle, whether or not it has read the
 * topic.
 */
function Notify({
  target,
  workspaceId,
  threadId,
  onDone,
}: {
  target: Target;
  workspaceId: string;
  threadId: number;
  onDone: () => void;
}) {
  const { t } = useTranslation();
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const { data: sessions, error } = useQuery({
    queryKey: ["forumPromptable", target.baseUrl, workspaceId],
    queryFn: () => api.forumPromptable(target, workspaceId),
    retry: false,
  });
  const send = useMutation({
    mutationFn: () => api.forumNotify(target, workspaceId, threadId, [...picked]),
  });
  const toggle = (id: string) =>
    setPicked((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  const describe = (s: ForumPromptable) => (s.title ? `${s.label} · ${s.title}` : s.label);

  return (
    <div className="forum-notify">
      <div className="small dim">{t("forum.notifyHint")}</div>
      {error && <div className="error">{String(error)}</div>}
      {sessions && sessions.length === 0 && (
        <div className="small dim">{t("forum.notifyNone")}</div>
      )}
      {sessions && sessions.length > 0 && !send.data && (
        <div className="forum-notify-list">
          {sessions.map((s) => (
            <label key={s.session_id} className="forum-notify-row">
              <input
                type="checkbox"
                checked={picked.has(s.session_id)}
                onChange={() => toggle(s.session_id)}
              />
              <span className="forum-notify-label">{describe(s)}</span>
            </label>
          ))}
        </div>
      )}
      {send.error && <div className="error">{String(send.error)}</div>}
      {send.data ? (
        <div className="forum-notify-actions">
          <span className="small">
            {t("forum.notifyQueued", { count: send.data.queued.length })}
            {send.data.skipped.length > 0 &&
              " " + t("forum.notifySkipped", { count: send.data.skipped.length })}
          </span>
          <button className="btn tiny" onClick={onDone}>
            {t("common.close")}
          </button>
        </div>
      ) : (
        <div className="forum-notify-actions">
          <button className="btn tiny" onClick={onDone}>
            {t("common.cancel")}
          </button>
          <button
            className="btn tiny primary"
            disabled={picked.size === 0 || send.isPending}
            onClick={() => send.mutate()}
          >
            {t("forum.notifySend", { count: picked.size })}
          </button>
        </div>
      )}
    </div>
  );
}

function Post({ post, author, isNew }: { post: ForumPost; author: string; isNew: boolean }) {
  const { t } = useTranslation();
  return (
    <div className={"forum-post" + (post.author_session_id === null ? " by-user" : "")}>
      <div className="forum-post-head small">
        <span className="forum-post-author">{author}</span>
        <KindChip kind={post.kind} />
        <span className="dim">{relTime(post.created_at)}</span>
        {isNew && <span className="forum-new">{t("forum.new")}</span>}
      </div>
      <MarkdownPreview content={post.body} />
    </div>
  );
}

/** Ctrl/⌘+Enter posts, the way chat and review boxes do. */
function submitOnModEnter(e: KeyboardEvent, submit: () => void) {
  if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
    e.preventDefault();
    submit();
  }
}

/**
 * The reply box, or, for an archived topic, why there is none. It stays
 * mounted either way, so a draft survives the topic being archived and
 * unarchived again.
 */
function Composer({
  target,
  workspaceId,
  threadId,
  archived,
  onPosted,
}: {
  target: Target;
  workspaceId: string;
  threadId: number;
  archived: boolean;
  onPosted: () => void;
}) {
  const { t } = useTranslation();
  const [body, setBody] = useState("");
  const [kind, setKind] = useState<ForumKind>("answer");
  const reply = useMutation({
    mutationFn: () => api.forumReply(target, workspaceId, threadId, { kind, body }),
    onSuccess: () => {
      setBody("");
      setKind("answer");
      onPosted();
    },
  });
  const submit = () => {
    if (body.trim() && !reply.isPending) reply.mutate();
  };
  if (archived) {
    return <div className="forum-archived-note small dim">{t("forum.archivedNote")}</div>;
  }
  return (
    <div className="forum-composer">
      <textarea
        className="input forum-textarea"
        rows={3}
        value={body}
        placeholder={t("forum.replyPlaceholder")}
        onChange={(e) => setBody(e.target.value)}
        onKeyDown={(e) => submitOnModEnter(e, submit)}
      />
      {reply.error && <div className="error">{String(reply.error)}</div>}
      <div className="forum-composer-actions">
        <KindSelect kinds={FORUM_KINDS} value={kind} onChange={setKind} />
        <span className="dim small forum-shortcut">{t("forum.shortcut")}</span>
        <button
          className="btn tiny primary"
          disabled={!body.trim() || reply.isPending}
          onClick={submit}
        >
          {reply.isPending ? t("forum.posting") : t("forum.reply")}
        </button>
      </div>
    </div>
  );
}

function NewTopic({
  target,
  workspaceId,
  onCancel,
  onCreated,
}: {
  target: Target;
  workspaceId: string;
  onCancel: () => void;
  onCreated: (id: number) => void;
}) {
  const { t } = useTranslation();
  const [kind, setKind] = useState<ForumKind>("question");
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const create = useMutation({
    mutationFn: () => api.forumCreateThread(target, workspaceId, { kind, title, body }),
    onSuccess: (r) => onCreated(r.thread.id),
  });
  const ready = title.trim() && body.trim() && !create.isPending;
  const submit = () => {
    if (ready) create.mutate();
  };
  return (
    <div className="forum-new-topic">
      <div className="forum-topic-bar">
        <button className="btn tiny forum-back" onClick={onCancel}>
          {t("forum.back")}
        </button>
        <strong>{t("forum.newTopic")}</strong>
      </div>
      <div className="forum-new-fields">
        <KindSelect kinds={FORUM_TOPIC_KINDS} value={kind} onChange={setKind} />
        <input
          className="input"
          autoFocus
          maxLength={200}
          value={title}
          placeholder={t("forum.titlePlaceholder")}
          onChange={(e) => setTitle(e.target.value)}
        />
      </div>
      <textarea
        className="input forum-textarea"
        rows={8}
        value={body}
        placeholder={t("forum.bodyPlaceholder")}
        onChange={(e) => setBody(e.target.value)}
        onKeyDown={(e) => submitOnModEnter(e, submit)}
      />
      {create.error && <div className="error">{String(create.error)}</div>}
      <div className="forum-composer-actions">
        <span className="dim small forum-shortcut">{t("forum.shortcut")}</span>
        <button className="btn tiny" onClick={onCancel}>
          {t("common.cancel")}
        </button>
        <button className="btn tiny primary" disabled={!ready} onClick={submit}>
          {create.isPending ? t("forum.posting") : t("forum.post")}
        </button>
      </div>
    </div>
  );
}

function KindSelect({
  kinds,
  value,
  onChange,
}: {
  kinds: ForumKind[];
  value: ForumKind;
  onChange: (k: ForumKind) => void;
}) {
  const { t } = useTranslation();
  return (
    <select
      className="input forum-kind-select"
      aria-label={t("forum.kindLabel")}
      value={value}
      onChange={(e) => onChange(e.target.value as ForumKind)}
    >
      {kinds.map((k) => (
        <option key={k} value={k}>
          {t(`forum.kind.${k}`)}
        </option>
      ))}
    </select>
  );
}
