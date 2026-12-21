//! Native file dialogs. Each runs on a helper thread and is owned by the main
//! window, so the editor keeps drawing, the dialog always stays above the main
//! window and a lost dialog can be brought back from the editor.
use super::*;
use duck_workshop::debug_report::note;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WindowHandle,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Ask {
    Open,
    Save,
    Folder,
}

type Then = Box<dyn FnOnce(&mut Workbench, PathBuf)>;

pub(super) struct Pending {
    result: mpsc::Receiver<Option<PathBuf>>,
    then: Then,
    title: String,
    opened: std::time::Instant,
}

/// The main window's native handles, captured from the first frame.
#[derive(Clone, Copy)]
pub(super) struct Parent {
    window: RawWindowHandle,
    display: RawDisplayHandle,
}
// SAFETY: these are plain OS handle values; the dialog thread only passes them
// to the OS as the dialog owner while the main window is alive.
unsafe impl Send for Parent {}

impl Parent {
    pub(super) fn of(frame: &eframe::Frame) -> Option<Self> {
        Some(Self {
            window: frame.window_handle().ok()?.as_raw(),
            display: frame.display_handle().ok()?.as_raw(),
        })
    }
    pub(super) fn hwnd(&self) -> isize {
        match self.window {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => 0,
        }
    }
}
impl HasWindowHandle for Parent {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        // SAFETY: the handle belongs to the main window, which outlives dialogs.
        Ok(unsafe { WindowHandle::borrow_raw(self.window) })
    }
}
impl HasDisplayHandle for Parent {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        // SAFETY: as above.
        Ok(unsafe { DisplayHandle::borrow_raw(self.display) })
    }
}

/// A save dialog with a suggested file name and one extension filter.
pub(super) fn save_dialog(name: &str, ext: &str) -> rfd::FileDialog {
    rfd::FileDialog::new()
        .set_file_name(name)
        .add_filter(ext, &[ext])
}

impl Workbench {
    /// Shows `dialog` and calls `then` with the chosen path. Cancelling calls
    /// nothing. Only one dialog is open at a time.
    pub(super) fn ask(
        &mut self,
        dialog: rfd::FileDialog,
        kind: Ask,
        title: &str,
        then: impl FnOnce(&mut Workbench, PathBuf) + 'static,
    ) {
        if self.dialog.is_some() {
            return;
        }
        let dialog = match &self.parent {
            Some(parent) => dialog.set_parent(parent),
            None => dialog,
        }
        .set_title(title);
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        note(format!("{kind:?} dialog opened: {title}"));
        let spawned = std::thread::Builder::new()
            .name("file-dialog".into())
            .spawn(move || {
                let path = match kind {
                    Ask::Open => dialog.pick_file(),
                    Ask::Save => dialog.save_file(),
                    Ask::Folder => dialog.pick_folder(),
                };
                let _ = tx.send(path);
                ctx.request_repaint();
            });
        if let Err(e) = spawned {
            self.message(Err(format!("Could not open the file window: {e}")));
            return;
        }
        self.dialog = Some(Pending {
            result: rx,
            then: Box::new(then),
            title: title.to_owned(),
            opened: std::time::Instant::now(),
        });
    }

    pub(super) fn poll_dialog(&mut self) {
        let Some(pending) = &self.dialog else {
            return;
        };
        match pending.result.try_recv() {
            Ok(path) => {
                let pending = self.dialog.take().expect("pending dialog");
                match path {
                    Some(path) => {
                        note(format!(
                            "Dialog '{}' chose {}",
                            pending.title,
                            path.display()
                        ));
                        (pending.then)(self, path);
                    }
                    None => {
                        note(format!("Dialog '{}' cancelled", pending.title));
                        // A cancelled save means there is nothing to restart after.
                        self.update_after_save = false;
                    }
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let pending = self.dialog.take().expect("pending dialog");
                note(format!(
                    "Dialog '{}' thread ended without a result",
                    pending.title
                ));
                self.update_after_save = false;
                self.message(Err(format!(
                    "The {} window closed unexpectedly. Help > Save debug report collects details.",
                    pending.title
                )));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Blocks the editor while a native dialog is open and offers to bring a
    /// hidden dialog back to the front. Drawn in every window of the app.
    pub(super) fn dialog_overlay(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.dialog else {
            return;
        };
        let title = pending.title.clone();
        let waited = pending.opened.elapsed();
        let mut show = false;
        let mut cancel = false;
        // One modal per window: the main window and the Siren preview each draw it.
        egui::Modal::new(egui::Id::new("native-dialog-open").with(ctx.viewport_id()))
            .frame(egui::Frame::window(&ctx.style()).inner_margin(0.))
            .show(ctx, |ui| {
                ui.set_width(420.);
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(20, 16))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&title).size(17.).color(TEXT));
                        ui.add_space(2.);
                        ui.label(
                            RichText::new("Finish or cancel this window to keep working.")
                                .color(CAPTION),
                        );
                        if waited.as_secs() >= 5 {
                            ui.label(
                                RichText::new("Can't see it? Show window brings it to the front.")
                                    .small()
                                    .color(MUTED),
                            );
                        }
                        ui.add_space(14.);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(egui::Button::new("Cancel").min_size(Vec2::new(72., 26.)))
                                .clicked()
                            {
                                cancel = true;
                            }
                            if primary(ui, "Show window").clicked() {
                                show = true;
                            }
                        });
                    });
            });
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        let hwnd = self.parent.map_or(0, |p| p.hwnd());
        if show {
            note(format!("Show window pressed for '{title}'"));
            native::bring_to_front(hwnd);
        }
        if cancel {
            note(format!("Cancel pressed for '{title}'"));
            native::close(hwnd);
        }
    }
}

#[cfg(windows)]
mod native {
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM},
        UI::WindowsAndMessaging::{
            EnumWindows, GW_OWNER, GetClassNameW, GetWindow, IsIconic, PostMessageW, SW_RESTORE,
            SetForegroundWindow, ShowWindow, WM_CLOSE,
        },
    };

    /// The file dialog owned by `owner`, found among top-level windows.
    fn dialog(owner: isize) -> Option<HWND> {
        struct Search {
            owner: HWND,
            found: Option<HWND>,
        }
        unsafe extern "system" fn each(hwnd: HWND, search: LPARAM) -> i32 {
            let search = unsafe { &mut *(search as *mut Search) };
            let mut class = [0u16; 16];
            let n = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), 16) }.max(0) as usize;
            if unsafe { GetWindow(hwnd, GW_OWNER) } == search.owner
                && String::from_utf16_lossy(&class[..n]) == "#32770"
            {
                search.found = Some(hwnd);
                return 0;
            }
            1
        }
        if owner == 0 {
            return None;
        }
        let mut search = Search {
            owner: owner as HWND,
            found: None,
        };
        unsafe { EnumWindows(Some(each), &mut search as *mut _ as LPARAM) };
        search.found
    }

    pub(super) fn bring_to_front(owner: isize) {
        if let Some(hwnd) = dialog(owner) {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
        }
    }

    pub(super) fn close(owner: isize) {
        if let Some(hwnd) = dialog(owner) {
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
    }
}

#[cfg(not(windows))]
mod native {
    pub(super) fn bring_to_front(_owner: isize) {}
    pub(super) fn close(_owner: isize) {}
}
