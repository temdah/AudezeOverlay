//! Async release checks. The UI only polls while a request is outstanding.
use super::*;
use crate::platform::updates::{self, Installer, Results};
use std::sync::mpsc::{self, Receiver, TryRecvError};

enum Reply {
    Checked(Results),
    Downloaded(Result<Installer, &'static str>),
}
#[derive(Default)]
pub(super) struct Updates {
    pending: Option<Receiver<Reply>>,
    downloading: bool,
    checked: Option<Results>,
    installer: Option<Installer>,
    failure: Option<&'static str>,
    notified: Option<String>,
}
impl Updates {
    pub(super) fn view(&self) -> dashboard::Updates {
        let upgrade = self
            .checked
            .as_ref()
            .and_then(|c| c.overlay.as_ref().ok()?.as_ref());
        let busy = self.pending.is_some();
        let text = if let Some(error) = self.failure {
            error.into()
        } else if busy {
            if self.downloading {
                "Downloading and verifying…"
            } else {
                "Checking for updates…"
            }
            .into()
        } else if self.installer.is_some() {
            "Verified and ready to install".into()
        } else if let Some(u) = upgrade {
            format!("Version {} available", u.version)
        } else {
            match self.checked.as_ref().map(|c| &c.overlay) {
                None => "Not checked",
                Some(Ok(_)) => "Up to date",
                Some(Err(e)) => e,
            }
            .into()
        };
        dashboard::Updates {
            text,
            busy,
            firmware: self.checked.as_ref().and_then(|c| c.firmware.ok()),
            firmware_error: self.checked.as_ref().is_some_and(|c| c.firmware.is_err()),
            upgrade: upgrade.is_some(),
            ready: self.installer.is_some(),
        }
    }
}

fn start(app: &mut App, job: impl FnOnce() -> Reply + Send + 'static) {
    let (tx, rx) = mpsc::sync_channel(1);
    app.updates.failure = None;
    if !app.shell.start_timer(Timer::UpdatePoll, 250)
        || std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let _ = tx.send(job());
            })
            .is_err()
    {
        app.shell.stop_timer(Timer::UpdatePoll);
        app.updates.failure = Some("Could not start update check");
        return;
    }
    app.updates.pending = Some(rx);
}
pub(in crate::ui) fn check_updates(app: &mut App) {
    if app.demo || app.updates.pending.is_some() {
        return;
    }
    app.updates.downloading = false;
    start(app, || Reply::Checked(updates::check()));
}
pub(in crate::ui) fn schedule_updates(app: &mut App) {
    app.shell.stop_timer(Timer::UpdateDaily);
    if !app.demo && app.config.check_updates {
        check_updates(app);
        app.shell.start_timer(Timer::UpdateDaily, 86_400_000);
    }
}
pub(super) fn poll(app: &mut App) {
    let Some(rx) = &app.updates.pending else {
        return;
    };
    match rx.try_recv() {
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Disconnected) => app.updates.failure = Some("Update check interrupted"),
        Ok(Reply::Checked(results)) => {
            if let Some(installer) = &app.updates.installer {
                if !results
                    .overlay
                    .as_ref()
                    .is_ok_and(|latest| latest.as_ref().is_some_and(|u| installer.matches(u)))
                {
                    app.updates.installer = None;
                }
            }
            app.updates.checked = Some(results);
        }
        Ok(Reply::Downloaded(Ok(setup))) => app.updates.installer = Some(setup),
        Ok(Reply::Downloaded(Err(e))) => app.updates.failure = Some(e),
    }
    app.shell.stop_timer(Timer::UpdatePoll);
    app.updates.pending = None;
    notify(app);
    request_draw(app);
}
pub(super) fn notify(app: &mut App) {
    let Some(results) = &app.updates.checked else {
        return;
    };
    let message = if let Ok(Some(u)) = &results.overlay {
        format!(
            "Overlay {} available. Open Settings → Headset & updates.",
            u.version
        )
    } else if results
        .firmware
        .is_ok_and(|latest| dashboard::firmware_due(&app.sound, latest))
    {
        "Headset firmware update available. Open the official Audeze app.".into()
    } else {
        return;
    };
    if app.updates.notified.as_ref() != Some(&message) {
        app.shell.update_notice(&message);
        app.updates.notified = Some(message);
    }
}
pub(super) fn install(app: &mut App) {
    if app.demo || app.updates.pending.is_some() {
        return;
    }
    if let Some(setup) = &app.updates.installer {
        if app
            .eq_editor
            .banks
            .iter()
            .flatten()
            .any(|d| d.dirty() || d.saving || d.previewing)
        {
            app.note = "Save or discard your EQ changes before updating.".into();
            return;
        }
        let prompt = concat!(
            "Close the overlay and run the verified Windows installer? ",
            "Setup will reopen the app. Portable users will get an installed copy."
        );
        if app
            .shell
            .confirm("Update Audeze Overlay", prompt, Buttons::OkCancel)
            == Choice::Ok
        {
            match setup.launch() {
                Ok(()) => app.shell.quit_later(),
                Err(e) => app.note = e.into(),
            }
        }
    } else if let Some(u) = app
        .updates
        .checked
        .as_ref()
        .and_then(|c| c.overlay.as_ref().ok()?.clone())
    {
        app.updates.downloading = true;
        start(app, move || Reply::Downloaded(u.stage()));
    }
}
