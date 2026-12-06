//! Prompting idle agents about forum posts meant for them (see
//! [`crate::forum`] → Prompts).
//!
//! The coordinator that prompts copilots
//! ([`SessionManager::spawn_copilot_coordinator`]) also calls
//! [`SessionManager::forum_tick`]. Each tick reads the posts written since the
//! last one and works out which sessions each post is for:
//!
//! - **A post by the user** is for the sessions it tags. If it tags none, it is
//!   for every agent session in its workspace.
//! - **A post by an agent** is for the sessions it tags, other than its author,
//!   unless an agent's tag started the turn it was written in (see below).
//! - **Notify** on a topic is for the sessions the user picked.
//!
//! Only live agent sessions that ASM can instruct qualify; shells don't. What a
//! session is owed waits until it is idle and nobody has typed into it for
//! [`copilot::USER_TYPING_GRACE`]. Then one line names every topic it is owed.
//! A topic it has read meanwhile is dropped, except one the user asked it to
//! look at. So is one archived (or deleted) meanwhile, since nobody can answer
//! in it. A prompt owed only to agents' tags waits for that session's
//! allowance ([`forum::AGENT_PROMPT_GAP`], [`forum::AGENT_PROMPTS_PER_HOUR`]).
//!
//! **Answers end the exchange.** A prompt owed only to agents' tags starts a
//! turn on their behalf, and so does a copilot review of such a turn
//! ([`Interaction::agent_started`]). The tags in what a session posts during
//! such a turn prompt no one. Every prompt an agent's tag causes is then one
//! step from something the user did, and no chain of tags between agents goes
//! on by itself. The user's posts and Notify don't count as agents' tags: a
//! turn they start is the user's.
//!
//! Like the copilot coordinator's, this state is in memory. After a restart,
//! the first tick starts from the newest post, so old posts prompt no one.

use std::collections::BTreeMap;

use super::*;
use crate::copilot;
use crate::db::PlacedPost;
use crate::forum::{self, ForumPost, PromptTopic, PromptWhy};

/// Posts one tick reads; the rest wait for the next.
const POSTS_PER_TICK: usize = 200;

#[derive(Debug, Default)]
pub(super) struct ForumPrompts {
    /// The newest post already sorted out. `None` until the first tick.
    seen: Option<i64>,
    /// What each session is owed, by topic.
    owed: HashMap<String, BTreeMap<i64, Owed>>,
    /// When agents' tags prompted each session, within the last hour.
    agent_prompts: HashMap<String, Vec<i64>>,
    /// Agents' posts written in a turn an agent's tag started, not sorted out
    /// yet: their tags prompt no one.
    quiet: HashSet<i64>,
}

#[derive(Debug, Clone)]
struct Owed {
    title: String,
    why: PromptWhy,
    /// The newest post behind it. A session that has read this far has
    /// seen it.
    post: i64,
}

impl ForumPrompts {
    fn owe(&mut self, session: &str, thread: i64, title: &str, why: PromptWhy, post: i64) {
        let topics = self.owed.entry(session.to_string()).or_default();
        match topics.get_mut(&thread) {
            Some(o) => {
                o.why = o.why.clone().max(why);
                o.post = o.post.max(post);
            }
            None => {
                topics.insert(
                    thread,
                    Owed {
                        title: title.to_string(),
                        why,
                        post,
                    },
                );
            }
        }
    }

    /// Whether agents' tags may prompt `session` now.
    fn agents_may_prompt(&mut self, session: &str, now: i64) -> bool {
        let hour = 60 * 60 * 1000;
        let gap = forum::AGENT_PROMPT_GAP.as_millis() as i64;
        let times = self.agent_prompts.entry(session.to_string()).or_default();
        times.retain(|&t| now - t < hour);
        times.len() < forum::AGENT_PROMPTS_PER_HOUR && times.last().is_none_or(|&t| now - t >= gap)
    }
}

/// The result of asking to notify sessions about a topic.
#[derive(Debug, Default, Serialize)]
pub struct Notified {
    /// Sessions that will be prompted once they are idle.
    pub queued: Vec<String>,
    /// Sessions that can't be: not running, not in this workspace, or not an
    /// agent ASM can instruct.
    pub skipped: Vec<String>,
}

/// A session a forum prompt can reach.
#[derive(Debug, Clone)]
pub struct Promptable {
    pub session_id: String,
    pub label: String,
    pub agent: String,
    pub copilot: bool,
}

impl SessionManager {
    /// One pass: sort out new posts, then prompt the sessions owed one that
    /// are free. Blocking.
    pub(super) fn forum_tick(&self, now: i64) {
        let Some(api) = self.agent_api.lock().clone() else {
            return;
        };
        if let Err(e) = self.collect_posts() {
            tracing::debug!("forum prompts: reading new posts failed: {e:#}");
        }
        let cmd = super::copilot::forum_command(&api);
        let owed: Vec<String> = self.forum_prompts.lock().owed.keys().cloned().collect();
        for session in owed {
            if let Err(e) = self.prompt_about_forum(&session, now, &cmd) {
                tracing::debug!(session = %session, "forum prompt failed: {e:#}");
            }
        }
    }

    /// The live sessions in `workspace_id` that a forum prompt can reach.
    pub fn forum_promptable(&self, workspace_id: &str) -> Result<Vec<Promptable>> {
        let ids: Vec<String> = self.live.lock().keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            let Some(s) = self.db.get_session(&id)? else {
                continue;
            };
            if s.workspace_id.as_deref() != Some(workspace_id)
                || s.status.is_terminal()
                || !copilot::AGENTS.contains(&s.agent_plugin_id.as_str())
            {
                continue;
            }
            let copilot = self.db.copilot_seat(&s.id)?.is_some();
            let label = if copilot {
                copilot::label(&s.id, &s.agent_plugin_id)
            } else {
                forum::Author::session(&s.id, &s.agent_plugin_id).label
            };
            out.push(Promptable {
                session_id: s.id,
                label,
                agent: s.agent_plugin_id,
                copilot,
            });
        }
        out.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(out)
    }

    /// Write agent session `session`'s post with `write`, which returns the
    /// post (`None` when there's nothing to write to). Returns it, and whether
    /// its tags will prompt no one because an agent's tag started the turn it
    /// was written in. The post is marked before the tick can see it.
    pub fn forum_agent_post<T>(
        &self,
        session: &str,
        write: impl FnOnce(&Db) -> Result<Option<(T, ForumPost)>>,
    ) -> Result<Option<(T, ForumPost, bool)>> {
        let answering = self.agent_started(session);
        // Held across the write, so the tick reads the post only once it's
        // marked: `collect_posts` checks the mark under this lock.
        let mut state = self.forum_prompts.lock();
        let Some((parent, post)) = write(&self.db)? else {
            return Ok(None);
        };
        let quiet = answering && !forum::tags(&post.body).is_empty();
        if quiet {
            state.quiet.insert(post.id);
        }
        Ok(Some((parent, post, quiet)))
    }

    /// The user asks `sessions` to look at topic `thread_id`. Each is prompted
    /// once it is idle, whether or not it has read the topic. Refused with
    /// [`forum::TopicArchived`] for an archived topic, which nobody can answer in.
    pub fn forum_notify(
        &self,
        workspace_id: &str,
        thread_id: i64,
        sessions: &[String],
    ) -> Result<Notified> {
        let (thread, _) = self
            .db
            .forum_thread(workspace_id, thread_id, None)?
            .ok_or_else(|| anyhow!("no such topic in this workspace's forum"))?;
        if thread.archived_at.is_some() {
            return Err(forum::TopicArchived(thread.id).into());
        }
        let reachable: HashSet<String> = self
            .forum_promptable(workspace_id)?
            .into_iter()
            .map(|p| p.session_id)
            .collect();
        let mut out = Notified::default();
        let mut state = self.forum_prompts.lock();
        for id in sessions {
            if reachable.contains(id) {
                state.owe(id, thread.id, &thread.title, PromptWhy::Asked, thread.last_post_id);
                out.queued.push(id.clone());
            } else {
                out.skipped.push(id.clone());
            }
        }
        Ok(out)
    }

    /// Sort out the posts written since the last tick.
    fn collect_posts(&self) -> Result<()> {
        let seen = self.forum_prompts.lock().seen;
        let Some(seen) = seen else {
            let newest = self.db.forum_max_post_id()?;
            let mut state = self.forum_prompts.lock();
            state.seen = Some(newest);
            state.quiet.retain(|&id| id > newest);
            return Ok(());
        };
        let posts = self.db.forum_posts_after(seen, POSTS_PER_TICK)?;
        let Some(last) = posts.last().map(|p| p.post.id) else {
            return Ok(());
        };
        let mut peers: HashMap<String, Vec<Promptable>> = HashMap::new();
        for placed in &posts {
            if !peers.contains_key(&placed.workspace_id) {
                let found = self.forum_promptable(&placed.workspace_id)?;
                peers.insert(placed.workspace_id.clone(), found);
            }
            let mut state = self.forum_prompts.lock();
            let targets = if state.quiet.remove(&placed.post.id) {
                Vec::new()
            } else {
                post_targets(placed, &peers[&placed.workspace_id])
            };
            for (session, why) in targets {
                state.owe(&session, placed.post.thread_id, &placed.topic_title, why, placed.post.id);
            }
        }
        self.forum_prompts.lock().seen = Some(last);
        Ok(())
    }

    /// Type the forum prompt `session` is owed, if it is free to take one.
    fn prompt_about_forum(&self, session: &str, now: i64, cmd: &str) -> Result<()> {
        let forget = || {
            self.forum_prompts.lock().owed.remove(session);
        };
        let Some(handle) = self.live_handle(session) else {
            forget();
            return Ok(());
        };
        let Some(sig) = self.interactions.lock().get(session).cloned() else {
            return Ok(());
        };
        if !sig.idle.load(Ordering::Relaxed) {
            return Ok(());
        }
        // The user's typing, or a prompt ASM just typed (a copilot's review
        // request): either way the session isn't free.
        let grace = copilot::USER_TYPING_GRACE.as_millis() as i64;
        if now - sig.last_input_ms.load(Ordering::Relaxed) < grace {
            return Ok(());
        }
        let Some(s) = self.db.get_session(session)? else {
            forget();
            return Ok(());
        };
        let Some(workspace) = s
            .workspace_id
            .as_deref()
            .map(|id| self.db.get_workspace(id))
            .transpose()?
            .flatten()
        else {
            forget();
            return Ok(());
        };

        // Drop what it has read on its own since, and what nobody can answer
        // in any more: a topic archived or deleted since.
        let owed = self
            .forum_prompts
            .lock()
            .owed
            .get(session)
            .cloned()
            .unwrap_or_default();
        let mut due: Vec<(i64, Owed)> = Vec::new();
        let mut read: Vec<(i64, i64)> = Vec::new();
        for (thread, o) in owed {
            if !self.db.forum_topic_open(thread)? {
                read.push((thread, o.post));
            } else if o.why == PromptWhy::Asked
                || self.db.forum_read_up_to(session, thread)? < o.post
            {
                due.push((thread, o));
            } else {
                read.push((thread, o.post));
            }
        }
        let tags_only = due.iter().all(|(_, o)| matches!(o.why, PromptWhy::Tagged(_)));
        {
            let mut state = self.forum_prompts.lock();
            if !due.is_empty() && tags_only && !state.agents_may_prompt(session, now) {
                clear(&mut state, session, &read);
                return Ok(());
            }
            let delivered: Vec<(i64, i64)> = due.iter().map(|(t, o)| (*t, o.post)).collect();
            clear(&mut state, session, &read);
            clear(&mut state, session, &delivered);
            if due.is_empty() {
                return Ok(());
            }
            if tags_only {
                state.agent_prompts.entry(session.to_string()).or_default().push(now);
            }
        }

        // Heaviest reason first, then the newest topic.
        due.sort_by(|(ta, a), (tb, b)| b.why.cmp(&a.why).then(tb.cmp(ta)));
        let topics: Vec<PromptTopic> = due
            .into_iter()
            .map(|(thread, o)| PromptTopic {
                thread,
                title: o.title,
                why: o.why,
            })
            .collect();
        let text = forum::prompt(&workspace.name, &topics, cmd);
        // Only agents' tags: the turn this starts answers them.
        let for_agent = tags_only;
        handle.send_input(text.as_bytes())?;
        self.note_prompt(session, text.as_bytes(), for_agent);
        std::thread::sleep(copilot::SUBMIT_DELAY);
        handle.send_input(b"\r")?;
        self.note_prompt(session, b"\r", for_agent);
        Ok(())
    }
}

/// Forget topics `session` was owed, each only up to the post given: a newer
/// post that arrived meanwhile stays owed.
fn clear(state: &mut ForumPrompts, session: &str, topics: &[(i64, i64)]) {
    let Some(owed) = state.owed.get_mut(session) else {
        return;
    };
    for (thread, post) in topics {
        if owed.get(thread).is_some_and(|o| o.post <= *post) {
            owed.remove(thread);
        }
    }
    if owed.is_empty() {
        state.owed.remove(session);
    }
}

/// Which of `peers` a post is for, and why.
fn post_targets(placed: &PlacedPost, peers: &[Promptable]) -> Vec<(String, PromptWhy)> {
    let tagged: Vec<&Promptable> = forum::tags(&placed.post.body)
        .iter()
        .flat_map(|t| peers.iter().filter(move |p| p.session_id.starts_with(t.as_str())))
        .collect();
    match &placed.post.author_session_id {
        None if tagged.is_empty() => peers
            .iter()
            .map(|p| (p.session_id.clone(), PromptWhy::Posted))
            .collect(),
        None => tagged
            .into_iter()
            .map(|p| (p.session_id.clone(), PromptWhy::Posted))
            .collect(),
        Some(author) => tagged
            .into_iter()
            .filter(|p| &p.session_id != author)
            .map(|p| {
                (
                    p.session_id.clone(),
                    PromptWhy::Tagged(placed.post.author_label.clone()),
                )
            })
            .collect(),
    }
}
