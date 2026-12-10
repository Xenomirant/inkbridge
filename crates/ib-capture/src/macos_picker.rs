//! Displays the user chose in macOS's screen-sharing picker
//! (`SCContentSharingPicker`, ADR-0020).
//!
//! A display chosen there is captured without the Screen Recording
//! permission and without macOS's warning about bypassing the picker. Each
//! choice is kept, by display, while the process runs: a dropped session
//! or a reconnecting tablet starts a new capture from it without asking.
//! A choice can't be saved, so after a restart the user chooses again.
//!
//! Which display a choice is needs `SCContentFilter.includedDisplays`
//! (macOS 15.2); older versions capture directly.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, Message, define_class, msg_send};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCContentSharingPicker, SCContentSharingPickerConfiguration,
    SCContentSharingPickerMode, SCContentSharingPickerObserver, SCShareableContentStyle, SCStream,
};

use crate::CaptureError;
use crate::macos::{Sendable, mac_displays};

/// How the host captures the screen on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacCapture {
    /// Only displays the user chose in the system picker, without the
    /// Screen Recording permission (macOS 15.2 or later; earlier versions
    /// capture directly).
    Picker,
    /// Any display, with the Screen Recording permission.
    Direct,
}

static PICKER: AtomicBool = AtomicBool::new(false);

/// Sets how this process captures from now on; [`MacCapture::Direct`]
/// until set. Captures already running keep their way.
pub fn set_mac_capture(capture: MacCapture) {
    PICKER.store(capture == MacCapture::Picker, Ordering::Relaxed);
}

/// Whether new captures use displays chosen in the picker.
pub fn uses_picker() -> bool {
    PICKER.load(Ordering::Relaxed) && picker_supported()
}

/// Whether this macOS can tell which display a choice in the picker is.
pub fn picker_supported() -> bool {
    objc2::available!(macos = 15.2)
}

/// What a capture of a display gets from the choices made so far.
#[derive(Debug, PartialEq, Eq)]
enum Answer<F> {
    /// The user chose it: capture with this filter.
    Chosen(F),
    /// Not chosen, and the picker isn't showing: show it now.
    Show,
    /// Not chosen yet: the picker is showing.
    Wait,
    /// The user declined: wait until a tablet asks anew.
    Declined,
}

/// The choices made in the picker, by display id.
#[derive(Debug)]
struct Choices<F> {
    chosen: BTreeMap<u32, F>,
    /// The picker is showing.
    showing: bool,
    /// The user cancelled the picker or stopped the sharing: it isn't shown
    /// again until a tablet asks anew ([`ask_again`](Self::ask_again)).
    declined: bool,
}

impl<F> Default for Choices<F> {
    fn default() -> Self {
        Self {
            chosen: BTreeMap::new(),
            showing: false,
            declined: false,
        }
    }
}

impl<F: Clone> Choices<F> {
    fn want(&mut self, display: u32) -> Answer<F> {
        if let Some(filter) = self.chosen.get(&display) {
            return Answer::Chosen(filter.clone());
        }
        if self.declined {
            Answer::Declined
        } else if self.showing {
            Answer::Wait
        } else {
            self.showing = true;
            Answer::Show
        }
    }

    /// The user chose `display` (`None`: a choice that isn't a display).
    fn picked(&mut self, display: Option<u32>, filter: F) {
        self.showing = false;
        if let Some(id) = display {
            self.chosen.insert(id, filter);
        }
    }

    /// The user cancelled the picker, or it couldn't be shown.
    fn cancelled(&mut self) {
        self.showing = false;
        self.declined = true;
    }

    /// The user stopped sharing `display` (in the menu bar).
    fn stopped(&mut self, display: u32) {
        self.chosen.remove(&display);
        self.declined = true;
    }

    /// A tablet asks for a picture anew: a declined picker may be shown again.
    fn ask_again(&mut self) {
        self.declined = false;
    }
}

type Filter = Sendable<Retained<SCContentFilter>>;

fn choices() -> MutexGuard<'static, Choices<Filter>> {
    static CHOICES: OnceLock<Mutex<Choices<Filter>>> = OnceLock::new();
    CHOICES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A tablet asks for a picture anew (a new capture): a picker the user
/// declined before is shown again when needed.
pub(crate) fn ask_again() {
    choices().ask_again();
}

/// The user stopped the sharing of `display` in the menu bar.
pub(crate) fn stopped(display: u32) {
    choices().stopped(display);
}

/// The filter for `display` if the user chose it; otherwise shows the
/// picker (once) and says what the user should do.
pub(crate) fn filter_for(display: u32) -> Result<Retained<SCContentFilter>, CaptureError> {
    let answer = choices().want(display);
    let name = mac_displays()
        .into_iter()
        .find(|d| d.id == u64::from(display))
        .map_or_else(|| "the screen".to_owned(), |d| format!("“{}”", d.name));
    match answer {
        Answer::Chosen(filter) => Ok(filter.0),
        Answer::Show => {
            show();
            Err(CaptureError::NotChosen(format!(
                "choose {name} in the window macOS shows on this Mac"
            )))
        }
        Answer::Wait => Err(CaptureError::NotChosen(format!(
            "choose {name} in the window macOS shows on this Mac"
        ))),
        Answer::Declined => Err(CaptureError::NotChosen(format!(
            "showing {name} was declined on this Mac; choose the display on the tablet to be \
             asked again"
        ))),
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class
    // implements no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "InkbridgePickerObserver"]
    struct Observer;

    unsafe impl NSObjectProtocol for Observer {}

    unsafe impl SCContentSharingPickerObserver for Observer {
        #[unsafe(method(contentSharingPicker:didCancelForStream:))]
        fn did_cancel(&self, _picker: &SCContentSharingPicker, _stream: Option<&SCStream>) {
            tracing::info!("the screen-sharing picker was cancelled");
            choices().cancelled();
        }

        #[unsafe(method(contentSharingPicker:didUpdateWithFilter:forStream:))]
        fn did_update(
            &self,
            _picker: &SCContentSharingPicker,
            filter: &SCContentFilter,
            _stream: Option<&SCStream>,
        ) {
            // SAFETY: plain property reads on a valid filter (macOS 15.2+,
            // checked by `uses_picker` before the picker is shown).
            let chosen = unsafe { filter.includedDisplays().firstObject() }
                // SAFETY: plain property read on a valid display.
                .map(|d| unsafe { d.displayID() });
            tracing::info!(display = ?chosen, "a display was chosen in the screen-sharing picker");
            choices().picked(chosen, Sendable(filter.retain()));
        }

        #[unsafe(method(contentSharingPickerStartDidFailWithError:))]
        fn did_fail(&self, error: &NSError) {
            tracing::warn!(
                "the screen-sharing picker didn't open: {}",
                error.localizedDescription()
            );
            choices().cancelled();
        }
    }
);

impl Observer {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: plain `-[NSObject init]` on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

/// Shows the system picker for one display, on the main thread (the app's
/// event loop runs there).
fn show() {
    DispatchQueue::main().exec_async(|| {
        static OBSERVER: OnceLock<Sendable<Retained<Observer>>> = OnceLock::new();
        // SAFETY: the shared picker and a new configuration are valid
        // objects, used on the main thread as AppKit UI must be; the
        // observer is kept alive for the process in `OBSERVER`.
        unsafe {
            let picker = SCContentSharingPicker::sharedPicker();
            OBSERVER.get_or_init(|| {
                let observer = Observer::new();
                picker.addObserver(ProtocolObject::from_ref(&*observer));
                Sendable(observer)
            });
            let config = SCContentSharingPickerConfiguration::new();
            config.setAllowedPickerModes(SCContentSharingPickerMode::SingleDisplay);
            // A running capture keeps its display: a change in the menu bar
            // would need the stream updated.
            config.setAllowsChangingSelectedContent(false);
            picker.setDefaultConfiguration(&config);
            picker.setActive(true);
            picker.presentPickerUsingContentStyle(SCShareableContentStyle::Display);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picker_shows_once_until_the_user_chooses() {
        let mut c = Choices::<&str>::default();
        assert_eq!(c.want(1), Answer::Show);
        assert_eq!(c.want(1), Answer::Wait, "already showing");
        c.picked(Some(1), "one");
        assert_eq!(c.want(1), Answer::Chosen("one"));
        assert_eq!(
            c.want(1),
            Answer::Chosen("one"),
            "kept for the next capture"
        );
    }

    /// Another display chosen than the one wanted: asked again for it.
    #[test]
    fn a_display_not_chosen_shows_the_picker_again() {
        let mut c = Choices::<&str>::default();
        assert_eq!(c.want(1), Answer::Show);
        c.picked(Some(2), "two");
        assert_eq!(c.want(1), Answer::Show);
        assert_eq!(c.want(2), Answer::Chosen("two"));
    }

    #[test]
    fn a_cancelled_picker_waits_until_a_tablet_asks_anew() {
        let mut c = Choices::<&str>::default();
        assert_eq!(c.want(1), Answer::Show);
        c.cancelled();
        assert_eq!(c.want(1), Answer::Declined);
        assert_eq!(c.want(1), Answer::Declined);
        c.ask_again();
        assert_eq!(c.want(1), Answer::Show);
    }

    #[test]
    fn sharing_stopped_forgets_the_choice() {
        let mut c = Choices::<&str>::default();
        assert_eq!(c.want(1), Answer::Show);
        c.picked(Some(1), "one");
        c.stopped(1);
        assert_eq!(c.want(1), Answer::Declined);
        c.ask_again();
        assert_eq!(c.want(1), Answer::Show);
    }

    /// A choice that is no display (it can't be, with the single-display
    /// mode) answers the picker without choosing anything.
    #[test]
    fn a_choice_without_a_display_chooses_nothing() {
        let mut c = Choices::<&str>::default();
        assert_eq!(c.want(1), Answer::Show);
        c.picked(None, "window");
        assert_eq!(c.want(1), Answer::Show);
    }
}
