//! Save checksums: write a list of what a finished transfer copied, for
//! checking the files with later. The agent writes it; this shows where,
//! how far it is, and what is not in the list.

use gannet_api::text::thousands;
use gannet_api::v1::{
    ChecksumFormat, ChecksumsPlan, PlanChecksumsRequest, SaveChecksumsRequest, SaveChecksumsUpdate,
    SavedChecksums,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::AgentLink;
use crate::model::human_bytes;
use crate::picker::{self, Ask};

/// The dialog's width.
const WIDTH: f32 = 600.;

/// Where the dialog stands.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    /// The agent is asked where the list would go.
    Planning,
    /// Waiting for Save.
    Ready,
    /// Being written, this far.
    Saving(SaveChecksumsUpdate),
    /// Written.
    Saved(SavedChecksums),
}

/// The dialog's content.
pub struct ChecksumsDialog {
    link: AgentLink,
    job: u64,
    step: Step,
    /// Where the list goes, once the agent said it.
    plan: Option<ChecksumsPlan>,
    error: Option<String>,
    /// Dropped with the dialog, which stops the agent's work for it.
    _work: Option<Task<()>>,
}

impl std::fmt::Debug for ChecksumsDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChecksumsDialog")
            .field("job", &self.job)
            .field("step", &self.step)
            .finish_non_exhaustive()
    }
}

impl ChecksumsDialog {
    fn new(link: AgentLink, job: u64, cx: &mut Context<'_, Self>) -> Self {
        let mut this = Self {
            link,
            job,
            step: Step::Planning,
            plan: None,
            error: None,
            _work: None,
        };
        this.ask_where(String::new(), cx);
        this
    }

    /// Ask for a free name in `folder` (empty: the transfer's target).
    fn ask_where(&mut self, folder: String, cx: &mut Context<'_, Self>) {
        self.step = Step::Planning;
        self.error = None;
        let answer = self.link.plan_checksums(PlanChecksumsRequest {
            job: self.job,
            format: ChecksumFormat::Xxh128.into(),
            folder,
        });
        self._work = Some(cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(plan) => this.plan = Some(plan),
                    Err(e) => this.error = Some(format!("Couldn't prepare the list: {e}")),
                }
                this.step = Step::Ready;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Pick another folder for the list.
    fn change_folder(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let now = self.plan.as_ref().map(|p| folder_of(&p.path));
        let ask = Ask::folder("Save the list to", "Save here", "Save to")
            .starting(now.as_deref().unwrap_or_default());
        let this = cx.weak_entity();
        picker::open(ask, window, cx, move |paths, _, cx| {
            if let Some(folder) = paths.into_iter().next() {
                let folder = folder.to_string_lossy().into_owned();
                let _ = this.update(cx, |this, cx| this.ask_where(folder, cx));
            }
        });
    }

    /// Write the list, unless that is done or going on.
    fn save(&mut self, cx: &mut Context<'_, Self>) {
        let Some(plan) = self.plan.clone().filter(|_| self.step == Step::Ready) else {
            return;
        };
        self.error = None;
        self.step = Step::Saving(SaveChecksumsUpdate::default());
        let mut news = self.link.save_checksums(SaveChecksumsRequest {
            job: self.job,
            format: ChecksumFormat::Xxh128.into(),
            path: plan.path,
        });
        self._work = Some(cx.spawn(async move |this, cx| {
            let mut done = false;
            while !done {
                let update = news.recv().await.unwrap_or_else(|| {
                    Err("the connection to the agent ended before the list was written".into())
                });
                let told = this.update(cx, |this, cx| {
                    match update {
                        Ok(SaveChecksumsUpdate {
                            saved: Some(saved), ..
                        }) => this.step = Step::Saved(saved),
                        Ok(update) => this.step = Step::Saving(update),
                        Err(e) => {
                            this.step = Step::Ready;
                            this.error = Some(format!("Couldn't save the list: {e}"));
                        }
                    }
                    cx.notify();
                    !matches!(this.step, Step::Saving(_))
                });
                done = told.unwrap_or(true);
            }
        }));
        cx.notify();
    }

    fn render_place(&self, cx: &Context<'_, Self>) -> AnyElement {
        let path = match (&self.step, &self.plan) {
            (Step::Saved(saved), _) => saved.path.clone(),
            (_, Some(plan)) => plan.path.clone(),
            _ => String::new(),
        };
        h_flex()
            .gap_3()
            .items_start()
            .min_h(px(28.))
            .child(
                div()
                    .flex_none()
                    .pt_0p5()
                    .text_color(cx.theme().muted_foreground)
                    .child(if matches!(self.step, Step::Saved(_)) {
                        "Saved as"
                    } else {
                        "Save as"
                    }),
            )
            .child(
                div()
                    .id("checksums-path")
                    .test_support()
                    .aria_label(path.clone())
                    .flex_1()
                    .min_w_0()
                    .pt_0p5()
                    .child(path),
            )
            .when(!matches!(self.step, Step::Saved(_)), |this| {
                this.child(
                    Button::new("checksums-folder")
                        .small()
                        .flex_none()
                        .label("Change folder…")
                        .disabled(self.step != Step::Ready)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.change_folder(window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn render_result(saved: &SavedChecksums, cx: &App) -> AnyElement {
        let sem = crate::palette::semantic(cx);
        let line = result_line(saved);
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .id("checksums-result")
                    .test_support()
                    .aria_label(line.clone())
                    .gap_1p5()
                    .items_start()
                    .child(
                        Icon::new(IconName::Check)
                            .with_size(px(13.))
                            .flex_none()
                            .mt_1()
                            .text_color(sem.done),
                    )
                    .child(div().min_w_0().child(line)),
            )
            .when(saved.left_out > 0, |this| {
                let title = format!("Not in the list: {}", files(saved.left_out));
                let more = saved
                    .left_out
                    .saturating_sub(saved.left_out_files.len() as u64);
                this.child(
                    h_flex()
                        .id("checksums-left-out")
                        .test_support()
                        .aria_label(title.clone())
                        .gap_1p5()
                        .text_color(sem.attention)
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .with_size(px(13.))
                                .flex_none(),
                        )
                        .child(title),
                )
                .child(
                    v_flex()
                        .id("checksums-left-out-files")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .border_1()
                        .border_color(cx.theme().border)
                        .p_2()
                        .gap_1()
                        .children(saved.left_out_files.iter().map(|f| {
                            v_flex().child(f.path.clone()).child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(f.reason.clone()),
                            )
                        }))
                        .when(more > 0, |this| {
                            this.child(format!("and {} more", files(more)))
                        }),
                )
            })
            .into_any_element()
    }
}

/// "1,284 files", "1 file".
fn files(n: u64) -> String {
    format!("{} file{}", thousands(n), if n == 1 { "" } else { "s" })
}

fn result_line(saved: &SavedChecksums) -> String {
    let mut line = format!("The list has {}.", files(saved.files));
    if saved.files_read > 0 {
        line += &format!(
            " {} of them {} there before the transfer and {} read now.",
            thousands(saved.files_read),
            if saved.files_read == 1 { "was" } else { "were" },
            if saved.files_read == 1 { "was" } else { "were" },
        );
    }
    line
}

/// How far writing is: the share done, and in words.
fn progress_of(u: &SaveChecksumsUpdate) -> (f32, String) {
    let share = |done: u64, all: u64| {
        if all == 0 {
            0.
        } else {
            (done as f64 / all as f64) as f32
        }
    };
    if u.bytes_to_read > 0 {
        (
            share(u.bytes_read, u.bytes_to_read),
            format!(
                "Reading files that were there before: {} of {}",
                human_bytes(u.bytes_read),
                human_bytes(u.bytes_to_read)
            ),
        )
    } else {
        (
            share(u.files_done, u.files_total),
            format!(
                "Looking at the files: {} of {}",
                thousands(u.files_done),
                thousands(u.files_total)
            ),
        )
    }
}

/// The folder a file is in.
fn folder_of(path: &str) -> String {
    std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Render for ChecksumsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let saving = matches!(self.step, Step::Saving(_));
        let done = matches!(self.step, Step::Saved(_));
        let folder = match &self.step {
            Step::Saved(saved) => folder_of(&saved.path),
            _ => String::new(),
        };
        v_flex()
            .id("checksums-dialog")
            .w_full()
            .gap_3()
            .text_sm()
            .when(!done, |this| {
                this.child(div().text_color(cx.theme().muted_foreground).child(
                    "A text file with a checksum for each copied file. \
                             With it, Check files\u{2026} here or xxhsum anywhere can \
                             tell later whether the files are still the same.",
                ))
            })
            .child(self.render_place(cx))
            .map(|this| match &self.step {
                Step::Saving(update) => {
                    let (share, text) = progress_of(update);
                    this.child(crate::ui::bar(share, text, cx.theme().progress_bar, cx))
                }
                Step::Saved(saved) => this.child(Self::render_result(saved, cx)),
                _ => this,
            })
            .when_some(self.error.clone(), |this, e| {
                this.child(crate::ui::field_error("checksums-error", e, cx))
            })
            .child(
                h_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_end()
                    .when(done, |this| {
                        this.child(
                            Button::new("checksums-open-folder")
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Open folder")
                                .on_click(move |_, _, cx| {
                                    cx.open_with_system(std::path::Path::new(&folder));
                                }),
                        )
                        .child(
                            Button::new("checksums-close")
                                .small()
                                .primary()
                                .label("Close")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                    })
                    .when(!done, |this| {
                        this.child(
                            Button::new("checksums-cancel")
                                .small()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("checksums-save")
                                .small()
                                .primary()
                                .label("Save")
                                .loading(saving)
                                .disabled(self.step != Step::Ready || self.plan.is_none())
                                .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                        )
                    }),
            )
    }
}

/// Open the dialog for finished job `job`, called `name` in the list.
pub fn open(link: AgentLink, job: u64, name: &str, window: &mut Window, cx: &mut App) {
    let view: Entity<ChecksumsDialog> = cx.new(|cx| ChecksumsDialog::new(link, job, cx));
    let title = SharedString::from(format!("Save checksums \u{b7} {name}"));
    window.open_dialog(cx, move |dialog, _, _| {
        let enter = view.clone();
        dialog
            .title(title.clone())
            .w(px(WIDTH))
            .on_ok(move |_, _, cx| {
                let saved = matches!(enter.read(cx).step, Step::Saved(_));
                enter.update(cx, |v, cx| v.save(cx));
                saved
            })
            .child(view.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_result_is_told_in_words() {
        let mut s = SavedChecksums {
            files: 1284,
            ..Default::default()
        };
        assert_eq!(result_line(&s), "The list has 1,284 files.");
        s.files_read = 1;
        assert_eq!(
            result_line(&s),
            "The list has 1,284 files. 1 of them was there before the transfer and was read now."
        );
    }

    #[test]
    fn progress_is_of_the_bytes_once_files_are_read() {
        let mut u = SaveChecksumsUpdate {
            files_done: 50,
            files_total: 200,
            ..Default::default()
        };
        assert_eq!(
            progress_of(&u),
            (0.25, "Looking at the files: 50 of 200".into())
        );
        (u.bytes_read, u.bytes_to_read) = (1_000, 2_000);
        assert_eq!(progress_of(&u).0, 0.5);
        assert_eq!(progress_of(&SaveChecksumsUpdate::default()).0, 0.);
    }
}
