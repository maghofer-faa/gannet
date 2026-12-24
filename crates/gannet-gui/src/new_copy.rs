//! What a draft card is set up with: the values of the draft being edited,
//! its target path's text field, and handing it to the agent. The card
//! draws it (`jobs_view/cards.rs`); values are checked with the `gannet
//! copy` parsers when Start is pressed, and nothing typed is lost.

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{AppContext as _, Context, Entity, SharedString, Subscription, Window};

use crate::agent_link::AgentLink;
use crate::copy_form::{Field, FormValues};
use crate::recent::RecentPeers;

/// The form's state; lives as long as the window and moves from draft to
/// draft.
pub struct NewCopyForm {
    link: AgentLink,
    inputs: Vec<Entity<InputState>>,
    values: FormValues,
    errors: Vec<(Field, String)>,
    submitting: bool,
    submit_error: Option<String>,
    recent: RecentPeers,
    last_job: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

/// What the form tells the window around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewCopyEvent {
    /// The copy was handed to the agent; the newest job's ID.
    Started(u64),
}

impl gpui_kit::EventEmitter<NewCopyEvent> for NewCopyForm {}

impl std::fmt::Debug for NewCopyForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCopyForm")
            .field("values", &self.values)
            .field("submitting", &self.submitting)
            .finish_non_exhaustive()
    }
}

impl NewCopyForm {
    /// A blank form; `recent` suggests senders.
    pub fn new(
        link: AgentLink,
        recent: RecentPeers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let inputs: Vec<_> = Field::ALL
            .iter()
            .map(|&f| {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(f.placeholder()));
                subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    // Enter starts nothing here: only the list knows which
                    // draft is being started.
                    move |this: &mut Self, input, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Change) {
                            this.values.set(f, input.read(cx).value().to_string());
                            // A field being corrected no longer shows its error.
                            this.errors.retain(|(e, _)| *e != f);
                            cx.notify();
                        }
                    },
                ));
                input
            })
            .collect();
        Self {
            link,
            inputs,
            // A copy on this PC is the common case; it comes first.
            values: FormValues {
                local: true,
                ..FormValues::default()
            },
            errors: Vec::new(),
            submitting: false,
            submit_error: None,
            recent,
            last_job: None,
            _subscriptions: subscriptions,
        }
    }

    /// What the form holds now.
    pub fn values(&self) -> &FormValues {
        &self.values
    }

    /// The fields that failed the last check, with why.
    pub fn errors(&self) -> &[(Field, String)] {
        &self.errors
    }

    /// Whether a submit is waiting for the agent.
    pub fn is_submitting(&self) -> bool {
        self.submitting
    }

    /// Whether the form moves files on this PC instead of copying them.
    pub fn is_move(&self) -> bool {
        self.values.local && self.values.move_sources
    }

    /// What is wrong with the draft, to show on its card: why the agent
    /// refused it, or the fields that cannot be read.
    pub fn problem(&self) -> Option<String> {
        self.submit_error
            .clone()
            .or_else(|| (!self.errors.is_empty()).then(|| errors_text(&self.errors)))
    }

    /// Why the agent refused the last submit, if it did.
    pub fn submit_error(&self) -> Option<&str> {
        self.submit_error.as_deref()
    }

    /// The ID of the last job this form started.
    pub fn last_job(&self) -> Option<u64> {
        self.last_job
    }

    /// Senders offered as shortcuts.
    pub fn recent(&self) -> &RecentPeers {
        &self.recent
    }

    pub fn input(&self, f: Field) -> &Entity<InputState> {
        &self.inputs[f.index()]
    }

    fn set_text(&mut self, f: Field, text: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.input(f)
            .update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
        self.values.set(f, text);
        self.errors.retain(|(e, _)| *e != f);
        cx.notify();
    }

    /// Fill in sender, source, destination and options as the copy had them
    /// that `jobs` are the targets of (Copy again); a job from an agent that
    /// did not record its options leaves the form's options as they are.
    pub fn fill_from(
        &mut self,
        jobs: &[gannet_api::v1::JobStatus],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(first) = jobs.first() else { return };
        self.fill_from_one(first, window, cx);
        // Those of several targets are known as they were given.
        let given = jobs.iter().filter_map(|j| j.request.as_ref());
        let mut given: Vec<String> = given.map(|r| r.dest.clone()).collect();
        if jobs.len() > 1
            && given.len() == jobs.len()
            && let Some(last) = given.pop()
        {
            self.values.earlier_dests = given;
            self.set_text(Field::Dest, &last, window, cx);
        }
    }

    fn fill_from_one(
        &mut self,
        job: &gannet_api::v1::JobStatus,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(request) = &job.request {
            self.values.apply_options(request);
            for f in std::iter::once(Field::Streams).chain(Field::FILTERS) {
                let text = self.values.get(f).to_owned();
                self.set_text(f, &text, window, cx);
            }
        }
        self.values.earlier_dests.clear();
        if job.from == "local" {
            // A local copy: the source path again; its dest held the
            // folder's own name, which a new copy adds again.
            self.values.local = true;
            let several = job.request.as_ref().map(|r| &r.local_sources);
            if let Some(several) = several.filter(|s| !s.is_empty()) {
                self.values.local_sources = several.clone();
                self.set_text(Field::Dest, &job.dest, window, cx);
                self.submit_error = None;
                return;
            }
            self.values.local_sources = vec![job.source.clone()];
            let ticks = std::mem::take(&mut self.values.picks).into_values().next();
            self.values
                .set_picks(job.source.clone(), ticks.unwrap_or_default());
            let dest = std::path::Path::new(&job.dest);
            let parent = match (
                dest.file_name(),
                std::path::Path::new(&job.source).file_name(),
            ) {
                (Some(d), Some(s)) if d == s => dest.parent().unwrap_or(dest),
                _ => dest,
            };
            self.set_text(Field::Dest, &parent.to_string_lossy(), window, cx);
            self.submit_error = None;
            return;
        }
        self.values.local = false;
        let (export, sub) = job.source.split_once('/').unwrap_or((&job.source, ""));
        self.set_text(Field::Peer, &job.from, window, cx);
        self.values.peer_device = (job.request.as_ref())
            .map(|r| r.device.clone())
            .unwrap_or_default();
        self.set_text(Field::Export, export, window, cx);
        self.set_text(Field::SubPath, sub, window, cx);
        self.values.set_landed(&job.dest);
        let dest = self.values.get(Field::Dest).to_owned();
        self.set_text(Field::Dest, &dest, window, cx);
        self.submit_error = None;
    }

    /// Copy `paths` (files on this PC) into `dest` at once, with the
    /// form's options (files dropped onto a favorite). Returns
    /// whether it went out; if the form has something to say, it does not,
    /// and the caller shows the form.
    pub fn copy_now(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        dest: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        self.open_local(paths, cx);
        self.values.earlier_dests.clear();
        self.set_text(Field::Dest, dest, window, cx);
        // A move always shows the form first: originals are deleted.
        if self.values.move_sources {
            return false;
        }
        self.submit(window, cx);
        self.errors.is_empty()
    }

    /// A copy of `paths` on this PC (files dropped onto the window): they
    /// replace the sources, the rest of the form stays.
    pub fn open_local(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<'_, Self>) {
        self.values.local = true;
        self.values.local_sources = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.errors.retain(|(e, _)| *e != Field::Sources);
        self.submit_error = None;
        cx.notify();
    }

    /// Copy from another PC (`false`) or of files on this PC (`true`).
    pub fn set_local(&mut self, local: bool, cx: &mut Context<'_, Self>) {
        self.values.local = local;
        self.errors.clear();
        self.submit_error = None;
        cx.notify();
    }

    /// Check the form and, if it is complete, ask the agent to start the
    /// copy. On success the sheet closes and the job shows in the list.
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.submit_waiting(Vec::new(), window, cx);
    }

    /// As [`Self::submit`]; `wait_for_free` are the bytes that must be free
    /// at each target before the copy to it starts.
    pub fn submit_waiting(
        &mut self,
        wait_for_free: Vec<u64>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.submitting {
            return;
        }
        self.submit_error = None;
        let spec = match self.values.spec() {
            Ok(spec) => gannet_api::copy::CopySpec {
                wait_for_free,
                ..spec
            },
            Err(errors) => {
                self.errors = errors;
                cx.notify();
                return;
            }
        };
        self.errors.clear();
        self.submitting = true;
        cx.notify();
        // One job, or more if two sources have the same name.
        let answers: Vec<_> = spec
            .requests()
            .into_iter()
            .map(|r| self.link.submit(r))
            .collect();
        let peer = (!self.values.local).then_some(spec.from);
        cx.spawn_in(window, async move |this, cx| {
            let mut last = None;
            let mut failed = None;
            for answer in answers {
                match answer
                    .await
                    .unwrap_or_else(|_| Err("the connection to the agent has ended".into()))
                {
                    Ok(id) => last = Some(id),
                    Err(e) => failed = Some(e),
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.submitting = false;
                if let Some(id) = last {
                    this.last_job = Some(id);
                    if let Some(peer) = &peer {
                        this.recent.remember(peer);
                    }
                }
                match (failed, last) {
                    (None, Some(id)) => {
                        let _ = window;
                        cx.emit(NewCopyEvent::Started(id));
                    }
                    (Some(e), _) => {
                        this.submit_error = Some(format!("Couldn't start the copy: {e}"));
                    }
                    (None, None) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show `values` (another draft's), replacing what the form holds.
    pub fn load(&mut self, values: FormValues, window: &mut Window, cx: &mut Context<'_, Self>) {
        for f in Field::ALL {
            if f == Field::Sources {
                continue;
            }
            let text = values.get(f).to_owned();
            self.input(f)
                .update(cx, |i, cx| i.set_value(text, window, cx));
        }
        self.values = values;
        self.errors.clear();
        self.submit_error = None;
        cx.notify();
    }

    /// Whether the form can start a copy, or what is still missing.
    pub fn readiness(&self) -> Result<(), String> {
        match self.values.spec() {
            Ok(_) => Ok(()),
            Err(errors) => Err(errors
                .first()
                .map(|(f, why)| format!("{}: {why}", f.label()))
                .unwrap_or_default()),
        }
    }

    /// Keep the form's job-agnostic options as the defaults for new drafts.
    pub fn save_as_default(&mut self, cx: &mut Context<'_, Self>) {
        let defaults = crate::copy_form::Defaults::of(&self.values);
        crate::prefs::update(cx, |p| p.defaults = Some(defaults));
        cx.notify();
    }

    /// Put the saved defaults (or the built-in ones) back into the form.
    pub fn reset_to_default(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let mut values = self.values.clone();
        crate::prefs::current(cx)
            .defaults
            .unwrap_or_default()
            .apply(&mut values);
        self.load(values, window, cx);
    }
}

/// Element ID of a field's input (also how tests find it).
pub fn field_id(f: Field) -> SharedString {
    SharedString::from(format!("field-{}", f.index()))
}

/// Fields that cannot be read, a sentence each.
pub fn errors_text(errors: &[(Field, String)]) -> String {
    errors
        .iter()
        .map(|(f, why)| format!("{}: {}", f.label(), field_message(why)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A parser's message as a sentence after its field's name. The value it quotes
/// first (`"x": …`) is the field's own text, so it is left out.
fn field_message(why: &str) -> String {
    let why = match why.strip_prefix('"').and_then(|r| r.split_once("\": ")) {
        Some((_, rest)) => rest,
        None => why,
    };
    let mut c = why.chars();
    let mut text: String = match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => return String::new(),
    };
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

#[cfg(test)]
mod tests {
    #[test]
    fn field_messages_are_sentences_without_the_value() {
        use super::field_message;
        assert_eq!(
            field_message("\"x\": expected host:port, e.g. a:1"),
            "Expected host:port, e.g. a:1."
        );
        assert_eq!(
            field_message("size \"10Q\": unknown unit"),
            "Size \"10Q\": unknown unit."
        );
    }
}
