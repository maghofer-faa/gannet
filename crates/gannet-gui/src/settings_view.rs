//! The Settings sheet: which folders this PC exports, where it listens for
//! receivers, who may use the agent, and how the agent runs.
//!
//! Primary task: change the exports and save. The sheet reads the agent's
//! settings file each time it opens and sends all of it with Save. The agent
//! checks it; a refused value shows its message under its own field and
//! nothing typed is lost. A change that applies only after the agent
//! restarts says so, with how to restart this agent (service or console).

use gannet_api::SettingField;
use gannet_api::v1::{AgentInfo, UpdateSettingsResponse};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Placement, Sizable as _, StyledExt as _,
    WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    form::{field, v_form},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    radio::{Radio, RadioGroup},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _, Subscription,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::AgentLink;
use crate::prefs::{self, ThemeChoice};
use crate::settings_model::{
    ExportRow, SaveError, SettingsValues, folder_name, restart_note, sentence, service_facts,
    this_pc,
};

/// Why nothing came back from the link.
const LINK_ENDED: &str = "the connection to the agent has ended";

/// The inputs of one export row.
struct ExportInputs {
    name: Entity<InputState>,
    path: Entity<InputState>,
    /// Who may see it, and the chosen PCs (kept as loaded).
    audience: i32,
    devices: Vec<String>,
    _subscriptions: [Subscription; 2],
}

/// The input of one allowed account.
struct UserInput {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// The sheet's state; lives as long as the window.
pub struct SettingsPanel {
    link: AgentLink,
    name: Entity<InputState>,
    listen: Entity<InputState>,
    listen_empty: bool,
    /// Where accepted files go.
    receive: Entity<InputState>,
    /// Ask where to put each accepted offer instead.
    ask_receive: bool,
    exports: Vec<ExportInputs>,
    users: Vec<UserInput>,
    loading: bool,
    load_error: Option<String>,
    saving: bool,
    error: Option<SaveError>,
    saved: Option<UpdateSettingsResponse>,
    /// The values as last read or saved, to tell unsaved changes.
    clean: Option<SettingsValues>,
    info: Option<AgentInfo>,
    /// Bumped on every load, so a late answer to an earlier one is ignored.
    generation: u64,
    _listen: Subscription,
    _name: Subscription,
    _receive: Subscription,
}

impl std::fmt::Debug for SettingsPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsPanel")
            .field("loading", &self.loading)
            .field("saving", &self.saving)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl SettingsPanel {
    /// An empty panel; [`open`] fills it from the agent.
    pub fn new(link: AgentLink, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let (listen, sub) = make_input("Not listening: this PC only receives", "", window, cx);
        let (name, name_sub) = make_input("Its two words", "", window, cx);
        let (receive, receive_sub) = make_input("Downloads\\gannet", "", window, cx);
        Self {
            link,
            receive,
            ask_receive: false,
            _receive: receive_sub,
            listen,
            listen_empty: true,
            exports: Vec::new(),
            users: Vec::new(),
            loading: false,
            load_error: None,
            saving: false,
            error: None,
            saved: None,
            clean: None,
            info: None,
            generation: 0,
            _listen: sub,
            _name: name_sub,
            name,
        }
    }

    /// What the sheet holds now.
    pub fn values(&self, cx: &App) -> SettingsValues {
        let text = |i: &Entity<InputState>| i.read(cx).value().to_string();
        SettingsValues {
            device_name: text(&self.name),
            listen: text(&self.listen),
            exports: self
                .exports
                .iter()
                .map(|e| ExportRow {
                    name: text(&e.name),
                    path: text(&e.path),
                    audience: e.audience,
                    devices: e.devices.clone(),
                })
                .collect(),
            allowed_users: self.users.iter().map(|u| text(&u.input)).collect(),
            receive_folder: text(&self.receive),
            ask_receive_folder: self.ask_receive,
        }
    }

    /// Whether the settings are still being read.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether a save waits for the agent.
    pub fn is_saving(&self) -> bool {
        self.saving
    }

    /// Why the last save was refused, if it was.
    pub fn error(&self) -> Option<&SaveError> {
        self.error.as_ref()
    }

    /// The agent's answer to the last save, if it took.
    pub fn saved(&self) -> Option<&UpdateSettingsResponse> {
        self.saved.as_ref()
    }

    /// Whether what is shown differs from what the agent has.
    pub fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.clean.as_ref().is_some_and(|c| *c != self.values(cx))
    }

    /// What to do for the last save to take effect, when it needs a restart.
    pub fn restart_note(&self) -> Option<String> {
        restart_note(self.saved.as_ref()?, self.info.as_ref())
    }

    /// Read the settings from the agent again (what was typed is replaced).
    pub fn load(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.load_error = None;
        self.error = None;
        self.saved = None;
        self.info = self.link.snapshot().info;
        cx.notify();
        let answer = self.link.settings();
        cx.spawn_in(window, async move |this, cx| {
            let result = answer.await.unwrap_or_else(|_| Err(LINK_ENDED.into()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(s) => {
                        let values = SettingsValues::from_api(&s);
                        this.set_values(&values, window, cx);
                        this.clean = Some(this.values(cx));
                    }
                    Err(e) => this.load_error = Some(format!("Couldn't read the settings: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_values(&mut self, v: &SettingsValues, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.name
            .update(cx, |i, cx| i.set_value(v.device_name.clone(), window, cx));
        self.listen
            .update(cx, |i, cx| i.set_value(v.listen.clone(), window, cx));
        self.listen_empty = v.listen.trim().is_empty();
        self.receive.update(cx, |i, cx| {
            i.set_value(v.receive_folder.clone(), window, cx)
        });
        self.ask_receive = v.ask_receive_folder;
        self.exports = v
            .exports
            .iter()
            .map(|e| {
                let mut row = export_inputs(&e.name, &e.path, window, cx);
                row.audience = e.audience;
                row.devices = e.devices.clone();
                row
            })
            .collect();
        self.users = v
            .allowed_users
            .iter()
            .map(|u| user_input(u, window, cx))
            .collect();
    }

    /// Check and save everything shown. The agent's answer shows in the
    /// sheet; the sheet stays open.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.saving || self.loading || self.load_error.is_some() {
            return;
        }
        self.error = None;
        self.saved = None;
        self.saving = true;
        cx.notify();
        let sent = self.values(cx);
        let answer = self.link.update_settings(sent.request());
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err(SaveError::general(LINK_ENDED)));
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                // The restart note depends on how the agent runs.
                this.info = this.link.snapshot().info.or(this.info.take());
                match result {
                    Ok(saved) => {
                        this.saved = Some(saved);
                        this.clean = Some(sent);
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A field was typed in: its error and the last save's note no longer
    /// describe what is shown.
    fn edited(&mut self, input: &Entity<InputState>, cx: &mut Context<'_, Self>) {
        let field = if input == &self.name {
            Some(SettingField::DeviceName)
        } else if input == &self.listen {
            self.listen_empty = input.read(cx).value().trim().is_empty();
            Some(SettingField::Listen)
        } else if let Some(i) = self
            .exports
            .iter()
            .position(|e| &e.name == input || &e.path == input)
        {
            Some(SettingField::Export(i))
        } else {
            self.users
                .iter()
                .position(|u| &u.input == input)
                .map(SettingField::AllowedUser)
        };
        if field.is_some() && self.error.as_ref().is_some_and(|e| e.field == field) {
            self.error = None;
        }
        self.saved = None;
        cx.notify();
    }

    /// Rows moved: errors that name a row by position no longer fit.
    fn rows_changed(&mut self, cx: &mut Context<'_, Self>) {
        if self.error.as_ref().is_some_and(|e| {
            matches!(
                e.field,
                Some(SettingField::Export(_) | SettingField::AllowedUser(_))
            )
        }) {
            self.error = None;
        }
        self.saved = None;
        cx.notify();
    }

    fn add_export(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let row = export_inputs("", "", window, cx);
        row.name.update(cx, |i, cx| i.focus(window, cx));
        self.exports.push(row);
        self.rows_changed(cx);
    }

    fn remove_export(&mut self, ix: usize, cx: &mut Context<'_, Self>) {
        if ix < self.exports.len() {
            self.exports.remove(ix);
            self.rows_changed(cx);
        }
    }

    fn add_user(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let row = user_input("", window, cx);
        row.input.update(cx, |i, cx| i.focus(window, cx));
        self.users.push(row);
        self.rows_changed(cx);
    }

    fn remove_user(&mut self, ix: usize, cx: &mut Context<'_, Self>) {
        if ix < self.users.len() {
            self.users.remove(ix);
            self.rows_changed(cx);
        }
    }

    /// Pick export `ix`'s folder; an unnamed export takes the folder's name.
    fn browse(&mut self, ix: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Export".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    let Some(row) = this.exports.get(ix) else {
                        return;
                    };
                    let path = dir.to_string_lossy().into_owned();
                    let (name, path_input) = (row.name.clone(), row.path.clone());
                    if name.read(cx).value().trim().is_empty() {
                        let suggested = folder_name(&path);
                        name.update(cx, |i, cx| i.set_value(suggested, window, cx));
                    }
                    crate::ui::set_path(&path_input, &path, window, cx);
                    this.edited(&path_input, cx);
                });
            }
        })
        .detach();
    }

    fn browse_receive(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Received files".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    let input = this.receive.clone();
                    crate::ui::set_path(&input, &dir.to_string_lossy(), window, cx);
                    this.edited(&input, cx);
                });
            }
        })
        .detach();
    }

    /// Where files other PCs send go, or whether to ask each time.
    fn render_receive(&self, cx: &Context<'_, Self>) -> AnyElement {
        let help = if self.ask_receive {
            "You choose a folder each time you accept something another PC sends."
        } else {
            "What you accept from another PC goes here, in a folder named after that PC."
        };
        v_form()
            .small()
            .child(
                field().label("Received files").description(help).child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Input::new(&self.receive)
                                            .id("settings-receive-folder")
                                            .small()
                                            .disabled(self.ask_receive),
                                    ),
                                )
                                .child(
                                    Button::new("settings-receive-browse")
                                        .small()
                                        .outline()
                                        .label("Browse…")
                                        .disabled(self.ask_receive)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.browse_receive(window, cx);
                                        })),
                                ),
                        )
                        .child(
                            Switch::new("settings-ask-receive")
                                .small()
                                .label("Ask every time")
                                .checked(self.ask_receive)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.ask_receive = *checked;
                                    cx.notify();
                                })),
                        ),
                ),
            )
            .into_any_element()
    }

    /// The agent's message for `field`, if the last save was refused there.
    fn field_error(&self, field: SettingField) -> Option<SharedString> {
        self.error
            .as_ref()
            .filter(|e| e.field == Some(field))
            .map(|e| sentence(&e.message).into())
    }

    fn error_line(&self, id: String, text: SharedString, cx: &Context<'_, Self>) -> AnyElement {
        crate::ui::field_error(id, text, cx)
    }

    /// The name others see for this PC; its two words stay underneath.
    fn render_this_pc(&self, _: &Context<'_, Self>) -> AnyElement {
        let Some((shown, words, code)) = self.info.as_ref().and_then(this_pc) else {
            // An agent from before identities has no name to change.
            return div().into_any_element();
        };
        let help = format!(
            "Other PCs see this one as {shown}. Its two words, {words} \u{b7} {code}, come \
             from its key and never change; leave the name empty to use them."
        );
        v_form()
            .small()
            .child(
                field()
                    .label("This PC's name")
                    .description(help)
                    .when_some(self.field_error(SettingField::DeviceName), |this, e| {
                        this.error(e)
                    })
                    .child(Input::new(&self.name).id("settings-device-name").small()),
            )
            .into_any_element()
    }

    fn render_exports(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let rows = self.exports.iter().enumerate().map(|(i, row)| {
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div().w(px(130.)).child(
                                Input::new(&row.name)
                                    .id(SharedString::from(format!("settings-export-name-{i}")))
                                    .small(),
                            ),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&row.path)
                                    .id(SharedString::from(format!("settings-export-path-{i}")))
                                    .small(),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("settings-export-browse-{i}")))
                                .small()
                                .outline()
                                .label("Browse…")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.browse(i, window, cx);
                                })),
                        )
                        .child({
                            let view = cx.entity().downgrade();
                            let current = row.audience;
                            Button::new(SharedString::from(format!("settings-export-audience-{i}")))
                                .small()
                                .outline()
                                .w(px(120.))
                                .label(crate::settings_model::audience_label(current))
                                .tooltip("Who may see and copy this export")
                                .dropdown_menu(move |menu, _, _| {
                                    use gannet_api::v1::ExportAudience as A;
                                    let pick = |a: A| {
                                        let view = view.clone();
                                        move |_: &gpui_kit::ClickEvent,
                                              _: &mut Window,
                                              cx: &mut App| {
                                            let _ = view.update(cx, |this, cx| {
                                                if let Some(row) = this.exports.get_mut(i) {
                                                    row.audience = a as i32;
                                                    cx.notify();
                                                }
                                            });
                                        }
                                    };
                                    let trusted = !matches!(
                                        A::try_from(current),
                                        Ok(A::ExportAnyone | A::ExportDevices)
                                    );
                                    menu.item(
                                        PopupMenuItem::new("Anyone on the network")
                                            .checked(current == A::ExportAnyone as i32)
                                            .on_click(pick(A::ExportAnyone)),
                                    )
                                    .item(
                                        PopupMenuItem::new("Trusted PCs only")
                                            .checked(trusted)
                                            .on_click(pick(A::ExportTrusted)),
                                    )
                                })
                        })
                        .child(
                            Button::new(SharedString::from(format!("settings-export-remove-{i}")))
                                .small()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Remove this export")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_export(i, cx);
                                })),
                        ),
                )
                .when_some(self.field_error(SettingField::Export(i)), |this, e| {
                    this.child(self.error_line(format!("settings-export-error-{i}"), e, cx))
                })
        });
        v_flex()
            .gap_2()
            .child(section_title(
                "Exports",
                "Folders other PCs may copy from, by name, and who may see each: anyone on \
                 the network (older gannet PCs too), or only PCs this one trusts. Changes \
                 apply at once while this PC is visible.",
                cx,
            ))
            .when(self.exports.is_empty(), |this| {
                this.child(div().text_sm().text_color(theme.muted_foreground).child(
                    match self.info.as_ref().filter(|i| !i.exports.is_empty()) {
                        // Exports given on the agent's command line apply
                        // this run, though the file has none.
                        Some(i) => format!(
                                "The settings file exports nothing. This run exports {}, given \
                                 on the agent's command line.",
                                i.exports
                                    .iter()
                                    .map(|e| e.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        None => "This PC exports nothing.".to_owned(),
                    },
                ))
            })
            .when(!self.exports.is_empty(), |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(div().w(px(130.)).child("Name"))
                        .child(div().flex_1().child("Folder")),
                )
            })
            .children(rows)
            .child(
                h_flex().child(
                    Button::new("settings-add-export")
                        .small()
                        .ghost()
                        .icon(IconName::Plus)
                        .label("Add export")
                        .on_click(cx.listener(|this, _, window, cx| this.add_export(window, cx))),
                ),
            )
            .into_any_element()
    }

    fn render_users(&self, cx: &Context<'_, Self>) -> AnyElement {
        let help = if cfg!(windows) {
            "Accounts that may use this agent besides the account it runs as and \
             administrators, as NAME or DOMAIN\\NAME. Takes effect when the agent restarts."
        } else {
            "A group whose members may use this agent, as group:NAME. Takes effect when the \
             agent restarts."
        };
        let rows = self.users.iter().enumerate().map(|(i, row)| {
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&row.input)
                                    .id(SharedString::from(format!("settings-user-{i}")))
                                    .small(),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("settings-user-remove-{i}")))
                                .small()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Remove this account")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_user(i, cx);
                                })),
                        ),
                )
                .when_some(self.field_error(SettingField::AllowedUser(i)), |this, e| {
                    this.child(self.error_line(format!("settings-user-error-{i}"), e, cx))
                })
        });
        v_flex()
            .gap_2()
            .child(section_title("Allowed users", help, cx))
            .children(rows)
            .child(
                h_flex().child(
                    Button::new("settings-add-user")
                        .small()
                        .ghost()
                        .icon(IconName::Plus)
                        .label(if cfg!(windows) {
                            "Add account"
                        } else {
                            "Add group"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.add_user(window, cx))),
                ),
            )
            .into_any_element()
    }

    fn render_agent(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let body: AnyElement = match &self.info {
            Some(info) => v_flex()
                .gap_1()
                .children(service_facts(info).into_iter().map(|(label, value)| {
                    h_flex()
                        .gap_2()
                        .items_start()
                        .text_sm()
                        .child(
                            div()
                                .w(px(110.))
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(crate::model::breakable_path(&value)),
                        )
                }))
                .into_any_element(),
            None => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("The agent has not said yet.")
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(section_title(
                "Agent",
                "How the agent on this PC runs. Change these with gannet-agent service.",
                cx,
            ))
            .child(body)
            .into_any_element()
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.loading {
            return h_flex()
                .gap_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().small())
                .child("Reading the agent's settings…")
                .into_any_element();
        }
        if let Some(e) = &self.load_error {
            return Alert::error("settings-load-error", e.clone())
                .small()
                .into_any_element();
        }
        let general_error = self
            .error
            .as_ref()
            .filter(|e| e.field.is_none())
            .map(|e| format!("Couldn't save: {}", sentence(&e.message)));
        let restart = self.restart_note();
        let applied = self
            .saved
            .as_ref()
            .filter(|s| !s.restart_needed)
            .map(|s| format!("Saved. {}", sentence(&s.message)).trim().to_owned());
        let running_on = self
            .info
            .as_ref()
            .map(|i| i.listen.clone())
            .filter(|l| !l.is_empty());
        let listen_help = match (self.listen_empty, running_on) {
            // The agent listens though the file says not to: the command line.
            (true, Some(at)) => format!(
                "The settings file has none, but this run listens on {at}, given on the \
                 agent's command line."
            ),
            (true, None) => "Not listening: this PC only receives copies. To let other PCs \
                             copy from it, enter an address such as 0.0.0.0:7700."
                .to_owned(),
            (false, _) => "Other PCs reach this one here while it is visible (the switch on the \
                           Remote tab). A change applies at once."
                .to_owned(),
        };
        v_flex()
            .gap_5()
            // Applies at once, and is what people come here for most.
            .child(render_appearance(cx))
            .child(self.render_this_pc(cx))
            .child(self.render_receive(cx))
            .child(self.render_exports(cx))
            .child(
                v_form().small().child(
                    field()
                        .label("Listen address")
                        .description(listen_help)
                        .when_some(self.field_error(SettingField::Listen), |this, e| {
                            this.error(e)
                        })
                        .child(Input::new(&self.listen).id("settings-listen").small()),
                ),
            )
            .child(self.render_users(cx))
            .child(self.render_agent(cx))
            .when_some(general_error, |this, e| {
                this.child(observed(
                    "settings-save-error",
                    Alert::error("save-error", e).small(),
                ))
            })
            .when_some(applied, |this, text| {
                this.child(observed(
                    "settings-saved",
                    Alert::success("saved", text).small(),
                ))
            })
            .when_some(restart, |this, text| {
                this.child(observed(
                    "settings-restart",
                    Alert::warning("restart", text)
                        .small()
                        .title("Saved. Restart the agent to apply it"),
                ))
            })
            .into_any_element()
    }
}

/// Light or dark for this window. It applies at once and is kept on this
/// PC; it is not part of the agent's settings, so Save does not touch it.
fn render_appearance(cx: &Context<'_, SettingsPanel>) -> AnyElement {
    let current = prefs::current(cx).theme;
    let selected = ThemeChoice::ALL.iter().position(|t| *t == current);
    v_flex()
        .gap_2()
        .child(section_title(
            "Appearance",
            "Light or dark for this window. It changes at once and is kept on this PC.",
            cx,
        ))
        .child(
            RadioGroup::horizontal("settings-theme")
                .children(ThemeChoice::ALL.map(|t| {
                    Radio::new(SharedString::from(format!("settings-theme-{}", t.label())))
                        .label(t.label())
                }))
                .selected_index(selected)
                .on_click(|ix, window, cx| {
                    let choice = ThemeChoice::ALL[*ix];
                    prefs::update(cx, |p| p.theme = choice);
                    prefs::apply_theme(choice, window, cx);
                }),
        )
        .into_any_element()
}

/// `child` under element ID `id`, which UI tests can find.
fn observed(id: &'static str, child: impl IntoElement) -> AnyElement {
    div().id(id).test_support().child(child).into_any_element()
}

/// A text input reporting its edits to the panel; Enter saves.
fn make_input(
    placeholder: &str,
    text: &str,
    window: &mut Window,
    cx: &mut Context<'_, SettingsPanel>,
) -> (Entity<InputState>, Subscription) {
    let placeholder = placeholder.to_owned();
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    if !text.is_empty() {
        input.update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
    }
    let sub = cx.subscribe_in(
        &input,
        window,
        |this: &mut SettingsPanel, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.edited(input, cx),
            InputEvent::PressEnter { .. } => this.save(window, cx),
            _ => {}
        },
    );
    (input, sub)
}

fn export_inputs(
    name: &str,
    path: &str,
    window: &mut Window,
    cx: &mut Context<'_, SettingsPanel>,
) -> ExportInputs {
    let (name, a) = make_input("Name", name, window, cx);
    let (path, b) = make_input("Folder on this PC", path, window, cx);
    ExportInputs {
        name,
        path,
        audience: 0,
        devices: Vec::new(),
        _subscriptions: [a, b],
    }
}

fn user_input(text: &str, window: &mut Window, cx: &mut Context<'_, SettingsPanel>) -> UserInput {
    let placeholder = if cfg!(windows) {
        "DOMAIN\\name"
    } else {
        "group:name"
    };
    let (input, sub) = make_input(placeholder, text, window, cx);
    UserInput {
        input,
        _subscription: sub,
    }
}

fn section_title(title: &str, help: &str, cx: &Context<'_, SettingsPanel>) -> AnyElement {
    v_flex()
        .gap_0p5()
        .child(div().text_sm().font_semibold().child(title.to_owned()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(help.to_owned()),
        )
        .into_any_element()
}

/// The sheet's pinned footer: Close and Save, following the panel.
pub struct SettingsActions {
    panel: Entity<SettingsPanel>,
    _observe: Subscription,
}

impl std::fmt::Debug for SettingsActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsActions").finish_non_exhaustive()
    }
}

impl SettingsActions {
    fn new(panel: Entity<SettingsPanel>, cx: &mut Context<'_, Self>) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            _observe: observe,
        }
    }
}

impl Render for SettingsActions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let p = self.panel.read(cx);
        let (saving, blocked) = (p.is_saving(), p.is_loading() || p.load_error.is_some());
        // Where the save stands, next to Save rather than at the end of the
        // sheet.
        let status = if p.has_unsaved_changes(cx) {
            Some(("Unsaved changes", cx.theme().muted_foreground))
        } else if p.saved().is_some_and(|s| s.restart_needed) {
            Some(("Saved · restart the agent to apply", cx.theme().warning))
        } else if p.saved().is_some() {
            Some(("Saved", cx.theme().success))
        } else {
            None
        };
        let panel = self.panel.clone();
        h_flex()
            .w_full()
            .justify_end()
            .gap_2()
            .child(
                div()
                    .id("settings-status")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .when_some(status, |this, (text, color)| {
                        this.text_color(color).child(text)
                    }),
            )
            .child(
                Button::new("settings-close")
                    .small()
                    .label("Close")
                    .on_click(|_, window, cx| window.close_sheet(cx)),
            )
            .child(
                Button::new("settings-save")
                    .small()
                    .primary()
                    .label("Save")
                    .loading(saving)
                    .disabled(saving || blocked)
                    .on_click(move |_, window, cx| {
                        panel.update(cx, |p, cx| p.save(window, cx));
                    }),
            )
    }
}

/// Open the Settings sheet for `panel` (kept by the caller) and read the
/// agent's settings into it.
pub fn open(panel: &Entity<SettingsPanel>, window: &mut Window, cx: &mut App) {
    panel.update(cx, |p, cx| p.load(window, cx));
    let actions = cx.new(|cx| SettingsActions::new(panel.clone(), cx));
    let content = panel.clone();
    window.open_sheet_at(Placement::Right, cx, move |sheet, _, _| {
        sheet
            .title("Settings")
            .size(gpui_kit::rems(crate::SHEET_WIDTH))
            .child(content.clone())
            .footer(actions.clone())
    });
}
