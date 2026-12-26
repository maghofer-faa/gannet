//! An icon in the panel for a copy that has no window: it says how far the
//! copy is, and shows a notice when that ends.
//!
//! Not every desktop has a place for such icons (GNOME needs an extension).
//! There, one quiet notice says that the copy runs.

use std::io;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use ksni::TrayMethods as _;
use ksni::menu::{MenuItem, StandardItem};
use notify_rust::{Hint, Notification, Urgency};
use tokio::sync::watch;

const NAME: &str = "gannet";
/// What a click on a notice is called.
const CLICKED: &str = "default";

/// Say `text` in a notice, and in the terminal if this was started from one.
pub fn tell(title: &str, text: &str) {
    eprintln!("{title}: {text}");
    let _ = notification(title, text).show();
}

/// The icon; it goes when this does.
pub struct Tray {
    /// `None` once it goes.
    says: Option<watch::Sender<String>>,
    clicked: Arc<dyn Fn() + Send + Sync>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray").finish_non_exhaustive()
    }
}

impl Tray {
    /// Show the icon, which says `tip` under the pointer. `clicked` is called
    /// on another thread for each click on it or on its notice.
    pub fn show(tip: &str, clicked: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let clicked: Arc<dyn Fn() + Send + Sync> = Arc::new(clicked);
        let (says, news) = watch::channel(tip.to_owned());
        let icon = Icon {
            tip: tip.to_owned(),
            picture: picture()?,
            clicked: clicked.clone(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let thread = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || runtime.block_on(keep(icon, news)))?;
        Ok(Self {
            says: Some(says),
            clicked,
            thread: Some(thread),
        })
    }

    /// Say `tip` from now on.
    pub fn say(&self, tip: &str) {
        if let Some(says) = &self.says {
            says.send_if_modified(|says| {
                let changed = says != tip;
                if changed {
                    tip.clone_into(says);
                }
                changed
            });
        }
    }

    /// Show a notice, and wait until it was closed or clicked, no longer than
    /// `patience`. It stays after that, but a click does nothing any more.
    pub fn notice(&self, title: &str, text: &str, wrong: bool, patience: Duration) {
        let mut notice = notification(title, text);
        notice.action(CLICKED, "Open gannet");
        if wrong {
            notice.icon("dialog-warning");
        }
        let Ok(shown) = notice.show() else { return };
        let (closed, over) = mpsc::channel();
        let clicked = self.clicked.clone();
        std::thread::spawn(move || {
            shown.wait_for_action(|action| {
                if action == CLICKED {
                    clicked();
                }
            });
            let _ = closed.send(());
        });
        let _ = over.recv_timeout(patience);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.says = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn notification(title: &str, text: &str) -> Notification {
    let mut notice = Notification::new();
    notice.appname(NAME).summary(title).body(text);
    notice
}

/// Show `icon` with the latest of `news` until there will be none.
async fn keep(icon: Icon, mut news: watch::Receiver<String>) {
    let tip = icon.tip.clone();
    match icon.spawn().await {
        Ok(shown) => {
            while news.changed().await.is_ok() {
                let tip = news.borrow_and_update().clone();
                shown.update(|icon| icon.tip = tip).await;
            }
            shown.shutdown().await;
        }
        Err(_) => {
            let (title, text) = tip.split_once('\n').unwrap_or((NAME, &tip));
            let _ = notification(title, text)
                .urgency(Urgency::Low)
                .hint(Hint::Transient(true))
                .show_async()
                .await;
        }
    }
}

/// The icon as the panel asks for it.
struct Icon {
    tip: String,
    picture: ksni::Icon,
    clicked: Arc<dyn Fn() + Send + Sync>,
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        NAME.into()
    }

    fn title(&self) -> String {
        NAME.into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![self.picture.clone()]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let (title, description) = self.tip.split_once('\n').unwrap_or((&self.tip, ""));
        ksni::ToolTip {
            title: title.into(),
            description: description.into(),
            ..ksni::ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        (self.clicked)();
    }

    /// Some panels show no tips, and a menu for every click.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu: Vec<MenuItem<Self>> = (self.tip.lines())
            .map(|line| {
                let line = StandardItem {
                    // An underscore marks a key to press.
                    label: line.replace('_', "__"),
                    enabled: false,
                    ..StandardItem::default()
                };
                line.into()
            })
            .collect();
        let open = StandardItem {
            label: "Open gannet".into(),
            activate: Box::new(|icon: &mut Self, _token| (icon.clicked)()),
            ..StandardItem::default()
        };
        menu.push(open.into());
        menu
    }
}

/// gannet's icon, as panels want it: four bytes for each point, alpha first.
fn picture() -> io::Result<ksni::Icon> {
    const PNG: &[u8] = include_bytes!("../../gannet-gui/assets/icon/gannet-64.png");
    let mut reader = png::Decoder::new(io::Cursor::new(PNG)).read_info()?;
    let size = reader.output_buffer_size().unwrap_or_default();
    let mut data = vec![0; size];
    let frame = reader.next_frame(&mut data)?;
    if (frame.color_type, frame.bit_depth) != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return Err(io::Error::other("the icon has other colors"));
    }
    for point in data.as_chunks_mut::<4>().0 {
        point.rotate_right(1);
    }
    let length = |n: u32| i32::try_from(n).map_err(io::Error::other);
    Ok(ksni::Icon {
        width: length(frame.width)?,
        height: length(frame.height)?,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_can_be_shown() {
        let icon = picture().unwrap();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.data.len(), 64 * 64 * 4);
        // See-through at the corner, and not in the middle.
        assert_eq!(icon.data[0], 0);
        assert_eq!(icon.data[(32 * 64 + 32) * 4], 255);
    }
}
