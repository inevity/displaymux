mod authorization_window;
mod client_object;
mod client_row;
mod fingerprint_window;
mod key_object;
mod key_row;
#[cfg(target_os = "macos")]
mod macos_privacy;
#[cfg(target_os = "macos")]
mod macos_status_item;
mod validation;
mod window;

use std::{env, process, str, sync::OnceLock};

use gtk::CssProvider;
use window::Window;

/// Local build's commit hash, set once by [`run`] before the GTK
/// main loop starts. Read by per-row UI to compare against each
/// peer's [`lan_mouse_ipc::ClientState::peer_commit`] for the
/// soft-warn version-mismatch indicator.
pub(crate) static LOCAL_COMMIT: OnceLock<[u8; 8]> = OnceLock::new();

/// Convenience: returns the local commit as an 8-char ASCII string,
/// or a placeholder if unset (which would indicate a programmer
/// error since [`run`] always sets it).
pub(crate) fn local_commit_str() -> String {
    LOCAL_COMMIT
        .get()
        .and_then(|c| std::str::from_utf8(c).ok())
        .unwrap_or("????????")
        .to_string()
}

use lan_mouse_ipc::FrontendEvent;

use adw::Application;
use gtk::{IconTheme, gdk::Display, glib::clone, prelude::*};
use gtk::{gio, glib, prelude::ApplicationExt};

use self::client_object::ClientObject;
use self::key_object::KeyObject;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum GtkError {
    #[error("gtk frontend exited with non zero exit code: {0}")]
    NonZeroExitCode(i32),
}

pub fn run(local_commit: [u8; 8]) -> Result<(), GtkError> {
    log::debug!("running gtk frontend");
    LOCAL_COMMIT
        .set(local_commit)
        .expect("local_commit set once");

    #[cfg(windows)]
    let ret = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024) // https://gitlab.gnome.org/GNOME/gtk/-/commit/52dbb3f372b2c3ea339e879689c1de535ba2c2c3 -> caused crash on windows
        .name("gtk".into())
        .spawn(gtk_main)
        .unwrap()
        .join()
        .unwrap();
    #[cfg(not(windows))]
    let ret = gtk_main();

    match ret {
        glib::ExitCode::SUCCESS => Ok(()),
        e => Err(GtkError::NonZeroExitCode(e.value())),
    }
}

fn gtk_main() -> glib::ExitCode {
    #[cfg(target_os = "macos")]
    {
        configure_macos_bundle_environment();
        install_macos_gtk_log_filter();
    }

    gio::resources_register_include!("lan-mouse.gresource").expect("Failed to register resources.");

    let app = Application::builder()
        .application_id("de.feschber.LanMouse")
        .build();

    app.connect_startup(|app| {
        load_css();
        load_icons();
        setup_actions(app);
        setup_menu(app);
    });
    app.connect_activate(build_ui);

    let args: Vec<&'static str> = vec![];
    app.run_with_args(&args)
}

#[cfg(target_os = "macos")]
fn install_macos_gtk_log_filter() {
    glib::log_set_writer_func(|level, fields| {
        if level == glib::LogLevel::Warning && is_gtk_theme_parser_warning(fields) {
            return glib::LogWriterOutput::Handled;
        }

        glib::log_writer_default(level, fields)
    });
}

#[cfg(target_os = "macos")]
fn is_gtk_theme_parser_warning(fields: &[glib::LogField<'_>]) -> bool {
    let mut domain = None;
    let mut message = None;

    for field in fields {
        match field.key() {
            "GLIB_DOMAIN" => domain = field.value_str(),
            "MESSAGE" => message = field.value_str(),
            _ => {}
        }
    }

    domain == Some("Gtk")
        && message.is_some_and(|message| message.starts_with("Theme parser warning: gtk.css:"))
}

#[cfg(target_os = "macos")]
fn configure_macos_bundle_environment() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let Some(contents) = exe
        .parent()
        .and_then(|dir| dir.parent())
        .map(std::path::Path::to_owned)
    else {
        return;
    };

    let share = contents.join("Resources").join("share");
    if !share.exists() {
        return;
    }

    let schemas = share.join("glib-2.0").join("schemas");
    if schemas.exists() {
        env::set_var("GSETTINGS_SCHEMA_DIR", schemas);
    }

    env::set_var("XDG_DATA_DIRS", &share);
    env::set_var(
        "GTK_DATA_PREFIX",
        contents.join("Resources").to_string_lossy().as_ref(),
    );
}

fn load_css() {
    let provider = CssProvider::default();
    provider.load_from_resource("de/feschber/LanMouse/style.css");
    gtk::style_context_add_provider_for_display(
        &Display::default().expect("Could not connect to a display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn load_icons() {
    let display = &Display::default().expect("Could not connect to a display.");
    let icon_theme = IconTheme::for_display(display);
    icon_theme.add_resource_path("/de/feschber/LanMouse/icons");
}

// Add application actions
fn setup_actions(app: &adw::Application) {
    // Quit action
    // This is important on macOS, where users expect a File->Quit action with a Cmd+Q shortcut.
    let quit_action = gio::SimpleAction::new("quit", None);
    quit_action.connect_activate({
        let app = app.clone();
        move |_, _| {
            app.quit();
        }
    });
    app.add_action(&quit_action);
}

// Set up a global menu
//
// Currently this is used only on macOS
fn setup_menu(app: &adw::Application) {
    let menu = gio::Menu::new();

    let file_menu = gio::Menu::new();
    file_menu.append(Some("Quit"), Some("app.quit"));
    menu.append_submenu(Some("_File"), &file_menu);

    app.set_menubar(Some(&menu))
}

fn build_ui(app: &Application) {
    log::debug!("connecting to lan-mouse-socket");
    let (mut frontend_rx, frontend_tx) = match lan_mouse_ipc::connect() {
        Ok(conn) => conn,
        Err(e) => {
            log::error!("{e}");
            process::exit(1);
        }
    };
    log::debug!("connected to lan-mouse-socket");

    let (sender, receiver) = async_channel::bounded(10);

    gio::spawn_blocking(move || {
        while let Some(e) = frontend_rx.next_event() {
            match e {
                Ok(e) => sender.send_blocking(e).unwrap(),
                Err(e) => {
                    log::error!("{e}");
                    break;
                }
            }
        }
    });

    let window = Window::new(app, frontend_tx);
    #[cfg(target_os = "macos")]
    {
        window.connect_close_request(|window| {
            window.set_visible(false);
            glib::Propagation::Stop
        });
        macos_status_item::setup(app, &window);
        // First-launch TCC prompts. No-op when already granted.
        macos_privacy::fire_initial_prompts();
        // Watch the Accessibility grant continuously for the lifetime
        // of the process. On a grant, swap the warning row into its
        // "relaunch required" state (the daemon subprocess already
        // bailed and can't recover without a restart). On a REVOKE,
        // quit immediately — an active CGEventTap at
        // HeadInsertEventTap can wedge system input if the process
        // lingers after losing AX, and forcing the process to exit is
        // the only bulletproof way to guarantee the kernel tears the
        // tap down.
        let window_weak = window.downgrade();
        let app_weak = app.downgrade();
        macos_privacy::watch_accessibility_state(move |change| match change {
            macos_privacy::AccessibilityChange::Granted => {
                if let Some(window) = window_weak.upgrade() {
                    window.present();
                    window.refresh_capture_emulation_status();
                }
            }
            macos_privacy::AccessibilityChange::Revoked => {
                log::warn!("Accessibility revoked — quitting to avoid wedging system input");
                if let Some(app) = app_weak.upgrade() {
                    app.quit();
                }
            }
        });
    }

    glib::spawn_future_local(clone!(
        #[weak]
        window,
        async move {
            loop {
                let notify = receiver.recv().await.unwrap_or_else(|_| process::exit(1));
                match notify {
                    FrontendEvent::Created(handle, client, state) => {
                        window.new_client(handle, client, state)
                    }
                    FrontendEvent::Deleted(client) => window.delete_client(client),
                    FrontendEvent::State(handle, config, state) => {
                        window.update_client_config(handle, config);
                        window.update_client_state(handle, state);
                    }
                    FrontendEvent::NoSuchClient(_) => {}
                    FrontendEvent::Error(e) => window.show_toast(e.as_str()),
                    FrontendEvent::Enumerate(clients) => window.update_client_list(clients),
                    FrontendEvent::PortChanged(port, msg) => window.update_port(port, msg),
                    FrontendEvent::CaptureStatus(s) => window.set_capture(s.into()),
                    FrontendEvent::EmulationStatus(s) => window.set_emulation(s.into()),
                    FrontendEvent::AuthorizedUpdated(keys) => window.set_authorized_keys(keys),
                    FrontendEvent::PublicKeyFingerprint(fp) => window.set_pk_fp(&fp),
                    FrontendEvent::ConnectionAttempt { fingerprint } => {
                        window.request_authorization(&fingerprint);
                    }
                    FrontendEvent::DeviceConnected {
                        fingerprint: _,
                        addr,
                    } => {
                        window.show_toast(format!("device connected: {addr}").as_str());
                    }
                    FrontendEvent::DeviceEntered {
                        fingerprint: _,
                        addr,
                        pos,
                    } => {
                        window.show_toast(format!("device entered: {addr} ({pos})").as_str());
                    }
                    FrontendEvent::IncomingDisconnected(addr) => {
                        window.show_toast(format!("{addr} disconnected").as_str());
                    }
                }
            }
        }
    ));

    #[cfg(not(target_os = "macos"))]
    window.present();

    // On macOS, default to presenting the main window on every launch
    // so the user gets a visible confirmation that the app is running
    // — including the post-grant relaunch and normal Dock/Finder/`open`
    // launches. Opt out by setting `LAN_MOUSE_HIDDEN=1` in the
    // environment (useful for a LaunchAgent / login-item configuration
    // where the user wants the app to come up quietly into the menu
    // bar only, with no window on boot).
    #[cfg(target_os = "macos")]
    if env::var_os("LAN_MOUSE_HIDDEN").is_none() {
        window.present();
    }
}

#[cfg(test)]
mod widget_tests {
    use std::{cell::RefCell, rc::Rc};

    use adw::subclass::prelude::ObjectSubclassIsExt;
    use gtk::{
        glib::{self, closure_local},
        prelude::*,
    };
    use lan_mouse_ipc::{ClientConfig, ClientState};

    use crate::{
        client_object::ClientObject, client_row::ClientRow,
        fingerprint_window::FingerprintWindow, validation, window::Window,
    };

    const VALID_FP: &str = "00:01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:\
                            10:11:12:13:14:15:16:17:18:19:1a:1b:1c:1d:1e:1f";

    #[test]
    fn gtk_widgets_enforce_inline_validation_and_accessibility() {
        if gtk::init().is_err() {
            return;
        }
        adw::init().expect("libadwaita init");
        gtk::gio::resources_register_include!("lan-mouse.gresource")
            .expect("register gresources");

        // 1. Shared helper toggles CSS error class, label text/visibility, and parent ListBoxRow.
        let entry = gtk::Entry::new();
        let label = gtk::Label::new(None);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&label));
        row.set_visible(false);
        label.set_visible(false);

        validation::set_validation_error(&entry, &label, Some(validation::PORT_RANGE_ERROR));
        assert!(entry.has_css_class("error"));
        assert_eq!(label.text(), validation::PORT_RANGE_ERROR);
        assert!(label.is_visible());
        assert!(row.is_visible());

        validation::set_validation_error(&entry, &label, None);
        assert!(!entry.has_css_class("error"));
        assert_eq!(label.text(), "");
        assert!(!label.is_visible());
        assert!(!row.is_visible());

        // 2. ClientRow blocks invalid port emissions and clears on valid input or set_port.
        let client_obj = ClientObject::new(0, ClientConfig::default(), ClientState::default());
        let client_row = ClientRow::new(&client_obj);
        client_row.bind(&client_obj);

        let emitted_ports: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_ports_clone = emitted_ports.clone();
        client_row.connect_closure(
            "request-port-change",
            false,
            closure_local!(move |_row: ClientRow, port: u32| {
                emitted_ports_clone.borrow_mut().push(port);
            }),
        );

        for invalid in ["0", "70000", "abc"] {
            client_row.imp().port.set_text(invalid);
            assert!(client_row.imp().port.has_css_class("error"));
            assert!(client_row.imp().port_error_label.is_visible());
            assert_eq!(
                client_row.imp().port_error_label.text(),
                validation::PORT_RANGE_ERROR
            );
        }
        assert!(emitted_ports.borrow().is_empty());

        client_row.imp().port.set_text("5050");
        assert!(!client_row.imp().port.has_css_class("error"));
        assert!(!client_row.imp().port_error_label.is_visible());
        assert_eq!(*emitted_ports.borrow(), vec![5050]);

        // set_port clears active validation errors when syncing backend state.
        client_row.imp().port.set_text("0");
        assert!(client_row.imp().port.has_css_class("error"));
        client_row.set_port(4242);
        assert!(!client_row.imp().port.has_css_class("error"));
        assert!(!client_row.imp().port_error_label.is_visible());

        // 3. FingerprintWindow validates on open, on change, and on confirm.
        let fp_win = FingerprintWindow::new(None);
        fp_win.present();
        let confirmed: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let confirmed_clone = confirmed.clone();
        fp_win.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(move |_w: FingerprintWindow, desc: String, fp: String| {
                confirmed_clone.borrow_mut().push((desc, fp));
            }),
        );

        assert!(fp_win.imp().description.has_css_class("error"));
        assert!(fp_win.imp().description_error_label.is_visible());
        assert!(fp_win.imp().fingerprint.has_css_class("error"));
        assert!(fp_win.imp().fingerprint_error_label.is_visible());
        assert!(!fp_win.imp().confirm_button.is_sensitive());

        // Malformed fingerprint keeps confirm disabled.
        fp_win.imp().description.set_text("Workstation");
        fp_win.imp().fingerprint.set_text("not-valid");
        assert!(!fp_win.imp().description.has_css_class("error"));
        assert!(fp_win.imp().fingerprint.has_css_class("error"));
        assert_eq!(
            fp_win.imp().fingerprint_error_label.text(),
            validation::FINGERPRINT_FORMAT_ERROR
        );
        assert!(!fp_win.imp().confirm_button.is_sensitive());

        // Valid uppercase fingerprint enables confirm and emits normalized lowercase.
        fp_win.imp().fingerprint.set_text(&VALID_FP.to_uppercase());
        assert!(!fp_win.imp().fingerprint.has_css_class("error"));
        assert!(!fp_win.imp().fingerprint_error_label.is_visible());
        assert!(fp_win.imp().confirm_button.is_sensitive());
        fp_win.imp().confirm_button.emit_clicked();
        assert_eq!(
            *confirmed.borrow(),
            vec![("Workstation".to_owned(), VALID_FP.to_owned())]
        );
        fp_win.close();

        // 4. Window port validation disables apply, blocks activate, and clears on cancel.
        let window: Window = gtk::glib::Object::builder().build();
        window.present();
        for invalid in ["0", "70000", "abc"] {
            window.imp().port_entry.set_text(invalid);
            assert!(window.imp().port_entry.has_css_class("error"));
            assert!(window.imp().port_error_label.is_visible());
            assert!(!window.imp().port_edit_apply.is_sensitive());
            // Pressing Enter while invalid must not reach frontend_request_writer (which is None).
            window.imp().port_entry.emit_by_name::<()>("activate", &[]);
        }

        window.imp().port_edit_cancel.emit_clicked();
        assert!(!window.imp().port_entry.has_css_class("error"));
        assert!(!window.imp().port_error_label.is_visible());
        assert!(!window.imp().port_edit_apply.is_visible());
        assert!(!window.imp().port_edit_cancel.is_visible());
        window.close();
    }
}

