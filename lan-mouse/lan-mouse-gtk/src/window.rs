mod imp;

use std::cell::Cell;
use std::collections::HashMap;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::{Object, clone};
use gtk::{
    NoSelection, gio,
    glib::{self, closure_local},
};

use lan_mouse_ipc::{
    ClientConfig, ClientHandle, ClientState, DEFAULT_PORT, FrontendRequest, FrontendRequestWriter,
    Position,
};

use crate::{
    authorization_window::AuthorizationWindow, fingerprint_window::FingerprintWindow,
    key_object::KeyObject, key_row::KeyRow,
};

use super::{client_object::ClientObject, client_row::ClientRow};

#[cfg(target_os = "macos")]
fn set_button_content_label(button: &gtk::Button, label: &str) {
    // The Reenable/Grant/Relaunch button wraps its icon+label in an
    // AdwButtonContent (see window.ui). Walk into it and swap the label
    // rather than GtkButton::set_label, which would replace the content
    // widget and drop the icon.
    if let Some(content) = button.child().and_downcast::<adw::ButtonContent>() {
        content.set_label(label);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AnnouncementPriority {
    Polite,
    Assertive,
}

#[derive(Default)]
pub(super) struct DnsAnnouncementTracker {
    resolving_by_client: HashMap<ClientHandle, bool>,
}

impl DnsAnnouncementTracker {
    pub(super) fn record_initial(&mut self, handle: ClientHandle, resolving: bool) {
        self.resolving_by_client.insert(handle, resolving);
    }

    pub(super) fn remove(&mut self, handle: ClientHandle) {
        self.resolving_by_client.remove(&handle);
    }

    pub(super) fn transition(
        &mut self,
        handle: ClientHandle,
        resolving: bool,
        resolved: bool,
        hostname: Option<&str>,
    ) -> Option<String> {
        let prev_resolving = self
            .resolving_by_client
            .insert(handle, resolving)
            .unwrap_or(false);
        let host = hostname.map(str::trim).filter(|h| !h.is_empty());

        match (prev_resolving, resolving) {
            (false, true) => Some(match host {
                Some(h) => format!("Resolving hostname {h}"),
                None => "Resolving hostname".to_string(),
            }),
            (true, false) => Some(if resolved {
                match host {
                    Some(h) => format!("Resolved hostname {h}"),
                    None => "Hostname resolved".to_string(),
                }
            } else {
                match host {
                    Some(h) => format!("No IP addresses found for {h}"),
                    None => "No IP addresses found".to_string(),
                }
            }),
            _ => None,
        }
    }
}

glib::wrapper! {
    pub struct Window(ObjectSubclass<imp::Window>)
        @extends adw::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl Window {
    pub(super) fn new(app: &adw::Application, conn: FrontendRequestWriter) -> Self {
        let window: Self = Object::builder().property("application", app).build();
        window
            .imp()
            .frontend_request_writer
            .borrow_mut()
            .replace(conn);
        window
    }

    fn clients(&self) -> gio::ListStore {
        self.imp()
            .clients
            .borrow()
            .clone()
            .expect("Could not get clients")
    }

    fn authorized(&self) -> gio::ListStore {
        self.imp()
            .authorized
            .borrow()
            .clone()
            .expect("Could not get authorized")
    }

    fn client_by_idx(&self, idx: u32) -> Option<ClientObject> {
        self.clients().item(idx).map(|o| o.downcast().unwrap())
    }

    fn authorized_by_idx(&self, idx: u32) -> Option<KeyObject> {
        self.authorized().item(idx).map(|o| o.downcast().unwrap())
    }

    fn row_by_idx(&self, idx: i32) -> Option<ClientRow> {
        self.imp()
            .client_list
            .get()
            .row_at_index(idx)
            .map(|o| o.downcast().expect("expected ClientRow"))
    }

    fn setup_authorized(&self) {
        let store = gio::ListStore::new::<KeyObject>();
        self.imp().authorized.replace(Some(store));
        let selection_model = NoSelection::new(Some(self.authorized()));
        self.imp().authorized_list.bind_model(
            Some(&selection_model),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let key_obj = obj.downcast_ref().expect("object of type `KeyObject`");
                    let row = window.create_key_row(key_obj);
                    row.connect_closure(
                        "request-delete",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: KeyRow| {
                                if let Some(key_obj) = window.authorized_by_idx(row.index() as u32)
                                {
                                    let description = key_obj.get_description();
                                    let fingerprint = key_obj.get_fingerprint();
                                    let body = format_key_revoke_body(&description, &fingerprint);
                                    let window_for_confirm = window.clone();
                                    window.confirm_destructive_action(
                                        "Revoke Authorization?",
                                        &body,
                                        "Revoke",
                                        move || {
                                            window_for_confirm
                                                .request_fingerprint_remove(fingerprint);
                                        },
                                    );
                                }
                            }
                        ),
                    );
                    row.upcast()
                }
            ),
        )
    }

    fn setup_clients(&self) {
        let model = gio::ListStore::new::<ClientObject>();
        self.imp().clients.replace(Some(model));

        let selection_model = NoSelection::new(Some(self.clients()));
        self.imp().client_list.bind_model(
            Some(&selection_model),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let client_object = obj
                        .downcast_ref()
                        .expect("Expected object of type `ClientObject`.");
                    let row = window.create_client_row(client_object);
                    row.connect_closure(
                        "request-hostname-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, hostname: String| {
                                log::debug!("request-hostname-change");
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let hostname = Some(hostname).filter(|s| !s.is_empty());
                                    /* changed in response to FrontendEvent
                                     * -> do not request additional update */
                                    window.request(FrontendRequest::UpdateHostname(
                                        client.handle(),
                                        hostname,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-port-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, port: u32| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::UpdatePort(
                                        client.handle(),
                                        port as u16,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-activate",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, active: bool| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    log::debug!(
                                        "request: {} client",
                                        if active { "activating" } else { "deactivating" }
                                    );
                                    window.request(FrontendRequest::Activate(
                                        client.handle(),
                                        active,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-delete",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let handle = client.handle();
                                    let hostname = client.get_data().hostname;
                                    let body = format_client_delete_body(hostname.as_deref());
                                    let window_for_confirm = window.clone();
                                    window.confirm_destructive_action(
                                        "Delete Client?",
                                        &body,
                                        "Delete",
                                        move || {
                                            window_for_confirm
                                                .request(FrontendRequest::Delete(handle));
                                        },
                                    );
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-dns",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::ResolveDns(
                                        client.get_data().handle,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-position-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, pos_idx: u32| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let position = match pos_idx {
                                        0 => Position::Left,
                                        1 => Position::Right,
                                        2 => Position::Top,
                                        _ => Position::Bottom,
                                    };
                                    window.request(FrontendRequest::UpdatePosition(
                                        client.handle(),
                                        position,
                                    ));
                                }
                            }
                        ),
                    );
                    row.upcast()
                }
            ),
        );
    }

    fn setup_icon(&self) {
        self.set_icon_name(Some("de.feschber.LanMouse"));
    }

    /// workaround for a bug in libadwaita that shows an ugly line beneath
    /// the last element if a placeholder is set.
    /// https://gitlab.gnome.org/GNOME/gtk/-/merge_requests/6308
    fn update_placeholder_visibility(&self) {
        let visible = self.clients().n_items() == 0;
        let placeholder = self.imp().client_placeholder.get();
        self.imp().client_list.set_placeholder(match visible {
            true => Some(&placeholder),
            false => None,
        });
    }

    fn update_auth_placeholder_visibility(&self) {
        let visible = self.authorized().n_items() == 0;
        let placeholder = self.imp().authorized_placeholder.get();
        self.imp().authorized_list.set_placeholder(match visible {
            true => Some(&placeholder),
            false => None,
        });
    }

    fn create_client_row(&self, client_object: &ClientObject) -> ClientRow {
        let row = ClientRow::new(client_object);
        row.bind(client_object);
        row
    }

    fn create_key_row(&self, key_object: &KeyObject) -> KeyRow {
        let row = KeyRow::new();
        row.bind(key_object);
        row
    }

    pub(super) fn new_client(
        &self,
        handle: ClientHandle,
        client: ClientConfig,
        state: ClientState,
    ) {
        let resolving = state.resolving;
        let resolved = !state.ips.is_empty();
        let client = ClientObject::new(handle, client, state);
        self.clients().append(&client);
        self.imp()
            .dns_tracker
            .borrow_mut()
            .record_initial(handle, resolving);
        self.update_placeholder_visibility();
        self.update_dns_state(handle, resolved);
    }

    pub(super) fn update_client_list(
        &self,
        clients: Vec<(ClientHandle, ClientConfig, ClientState)>,
    ) {
        for (handle, client, state) in clients {
            if self.client_idx(handle).is_some() {
                self.update_client_config(handle, client);
                self.update_client_state(handle, state);
            } else {
                self.new_client(handle, client, state);
            }
        }
    }

    pub(super) fn update_port(&self, port: u16, msg: Option<String>) {
        if let Some(msg) = msg {
            self.show_toast(msg.as_str());
        }
        self.imp().set_port(port);
    }

    fn client_idx(&self, handle: ClientHandle) -> Option<usize> {
        self.clients()
            .iter::<ClientObject>()
            .position(|c| c.ok().map(|c| c.handle() == handle).unwrap_or_default())
    }

    pub(super) fn delete_client(&self, handle: ClientHandle) {
        let Some(idx) = self.client_idx(handle) else {
            log::warn!("could not find client with handle {handle}");
            return;
        };

        self.clients().remove(idx as u32);
        self.imp().dns_tracker.borrow_mut().remove(handle);
        if self.clients().n_items() == 0 {
            self.update_placeholder_visibility();
        }
    }

    pub(super) fn update_client_config(&self, handle: ClientHandle, client: ClientConfig) {
        let Some(row) = self.row_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        row.set_hostname(client.hostname);
        row.set_port(client.port);
        row.set_position(client.pos);
    }

    pub(super) fn update_client_state(&self, handle: ClientHandle, state: ClientState) {
        let Some(row) = self.row_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        let Some(client_object) = self.client_object_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };

        /* activation state */
        row.set_active(state.active);

        /* dns state */
        let resolved = !state.ips.is_empty();
        let hostname = client_object.hostname();
        let dns_announcement = self.imp().dns_tracker.borrow_mut().transition(
            handle,
            state.resolving,
            resolved,
            hostname.as_deref(),
        );
        client_object.set_resolving(state.resolving);

        self.update_dns_state(handle, resolved);
        let ips = state
            .ips
            .into_iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>();
        client_object.set_ips(ips);

        /* peer build version (drives the version-match indicator) */
        client_object.set_property(
            "peer-commit",
            crate::client_object::peer_commit_to_string(state.peer_commit),
        );
        row.refresh_version_status();

        if let Some(msg) = dns_announcement {
            self.announce_status(&msg, AnnouncementPriority::Polite);
        }
    }

    fn client_object_for_handle(&self, handle: ClientHandle) -> Option<ClientObject> {
        self.client_idx(handle)
            .and_then(|i| self.client_by_idx(i as u32))
    }

    fn row_for_handle(&self, handle: ClientHandle) -> Option<ClientRow> {
        self.client_idx(handle)
            .and_then(|i| self.row_by_idx(i as i32))
    }

    fn update_dns_state(&self, handle: ClientHandle, resolved: bool) {
        if let Some(client_row) = self.row_for_handle(handle) {
            client_row.set_dns_state(resolved);
        }
    }

    fn request_port_change(&self) {
        let port = self
            .imp()
            .port_entry
            .get()
            .text()
            .as_str()
            .parse::<u16>()
            .unwrap_or(DEFAULT_PORT);
        self.request(FrontendRequest::ChangePort(port));
    }

    fn request_capture(&self) {
        self.request(FrontendRequest::EnableCapture);
    }

    fn request_emulation(&self) {
        self.request(FrontendRequest::EnableEmulation);
    }

    fn request_client_create(&self) {
        self.request(FrontendRequest::Create);
    }

    fn open_fingerprint_dialog(&self, fp: Option<String>) {
        let window = FingerprintWindow::new(fp);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: FingerprintWindow, desc: String, fp: String| {
                    parent.request_fingerprint_add(desc, fp);
                    w.close();
                }
            ),
        );
        window.present();
    }

    fn confirm_destructive_action(
        &self,
        heading: &str,
        body: &str,
        confirm_label: &str,
        on_confirm: impl FnOnce() + 'static,
    ) {
        let dialog = build_confirm_dialog(Some(self), heading, body, confirm_label, on_confirm);
        dialog.present();
    }

    fn request_fingerprint_add(&self, desc: String, fp: String) {
        self.request(FrontendRequest::AuthorizeKey(desc, fp));
    }

    fn request_fingerprint_remove(&self, fp: String) {
        self.request(FrontendRequest::RemoveAuthorizedKey(fp));
    }

    fn request(&self, request: FrontendRequest) {
        let mut requester = self.imp().frontend_request_writer.borrow_mut();
        let requester = requester.as_mut().unwrap();
        if let Err(e) = requester.request(request) {
            log::error!("error sending message: {e}");
        };
    }

    pub(super) fn announce_status(&self, msg: &str, priority: AnnouncementPriority) {
        if msg.trim().is_empty() {
            return;
        }

        #[cfg(feature = "v4_14")]
        {
            let gtk_priority = match priority {
                AnnouncementPriority::Polite => gtk::AccessibleAnnouncementPriority::Medium,
                AnnouncementPriority::Assertive => gtk::AccessibleAnnouncementPriority::High,
            };
            self.announce(msg, gtk_priority);
        }

        #[cfg(not(feature = "v4_14"))]
        {
            let _ = priority;
            let announcer = &self.imp().status_announcer;
            if announcer.text().as_str() == msg {
                announcer.set_text("");
            }
            announcer.set_text(msg);
        }
    }

    pub(super) fn show_status_toast(&self, msg: &str, priority: AnnouncementPriority) {
        let toast = adw::Toast::new(msg);
        self.add_toast(toast);
        self.announce_status(msg, priority);
    }

    pub(super) fn show_toast(&self, msg: &str) {
        self.show_status_toast(msg, AnnouncementPriority::Polite);
    }

    pub(super) fn show_error_toast(&self, msg: &str) {
        self.show_status_toast(msg, AnnouncementPriority::Assertive);
    }

    pub(super) fn add_toast(&self, toast: adw::Toast) {
        let toast_overlay = &self.imp().toast_overlay;
        toast_overlay.add_toast(toast);
    }

    pub(super) fn set_capture(&self, active: bool) {
        self.imp().capture_active.replace(active);
        self.update_capture_emulation_status();
    }

    pub(super) fn set_emulation(&self, active: bool) {
        self.imp().emulation_active.replace(active);
        self.update_capture_emulation_status();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn refresh_capture_emulation_status(&self) {
        self.update_capture_emulation_status();
    }

    fn update_capture_emulation_status(&self) {
        let capture = self.imp().capture_active.get();
        let emulation = self.imp().emulation_active.get();

        #[cfg(target_os = "macos")]
        {
            // On macOS, capture and emulation share the same TCC gate
            // (Accessibility). Collapse to a single warning row —
            // emulation_status_row stays hidden and capture_status_row
            // doubles as the shared status indicator. Its text and
            // button mutate based on whether we're waiting for AX or
            // waiting for the user to relaunch the app.
            let anything_off = !capture || !emulation;
            self.imp().emulation_status_row.set_visible(false);
            self.imp().capture_status_row.set_visible(anything_off);
            self.imp().capture_emulation_group.set_visible(anything_off);

            if anything_off {
                self.update_macos_warning_row_text();
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            self.imp().capture_status_row.set_visible(!capture);
            self.imp().emulation_status_row.set_visible(!emulation);
            self.imp()
                .capture_emulation_group
                .set_visible(!capture || !emulation);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_macos_warning_row_text(&self) {
        let row = &self.imp().capture_status_row;
        let button = &self.imp().input_capture_button;

        if crate::macos_privacy::accessibility_granted() {
            // AX granted but capture/emulation still off → the daemon
            // subprocess bailed at startup and needs a fresh process to
            // re-initialize with the new grant in place.
            row.set_title("relaunch required");
            row.set_subtitle("Accessibility granted — restart to activate capture and emulation");
            set_button_content_label(button, "Relaunch");
        } else {
            // AX missing → send the user to System Settings.
            row.set_title("input capture is disabled");
            row.set_subtitle("grant Accessibility permission to enable");
            set_button_content_label(button, "Grant");
        }
    }

    pub(super) fn set_authorized_keys(&self, fingerprints: HashMap<String, String>) {
        let authorized = self.authorized();
        // clear list
        authorized.remove_all();
        // insert fingerprints
        for (fingerprint, description) in fingerprints {
            let key_obj = KeyObject::new(description, fingerprint);
            authorized.append(&key_obj);
        }
        self.update_auth_placeholder_visibility();
    }

    pub(super) fn set_pk_fp(&self, fingerprint: &str) {
        self.imp().fingerprint_row.set_subtitle(fingerprint);
    }

    pub(super) fn request_authorization(&self, fingerprint: &str) {
        if let Some(w) = self.imp().authorization_window.borrow_mut().take() {
            w.close();
        }
        let window = AuthorizationWindow::new(fingerprint);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: AuthorizationWindow, fp: String| {
                    w.close();
                    parent.open_fingerprint_dialog(Some(fp));
                }
            ),
        );
        window.connect_closure(
            "cancel-clicked",
            false,
            closure_local!(move |w: AuthorizationWindow| {
                w.close();
            }),
        );
        window.present();
        self.imp().authorization_window.replace(Some(window));
    }
}

fn build_confirm_dialog(
    parent: Option<&impl IsA<gtk::Window>>,
    heading: &str,
    body: &str,
    confirm_label: &str,
    on_confirm: impl FnOnce() + 'static,
) -> adw::MessageDialog {
    let dialog = adw::MessageDialog::new(parent, Some(heading), Some(body));
    dialog.set_modal(true);
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("confirm", confirm_label);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");

    let on_confirm = Cell::new(Some(on_confirm));
    dialog.connect_response(Some("confirm"), move |_, _| {
        if let Some(cb) = on_confirm.take() {
            cb();
        }
    });

    dialog
}

fn format_client_delete_body(hostname: Option<&str>) -> String {
    let target = hostname
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed client");
    format!("Delete \"{target}\"? This action cannot be undone.")
}

fn format_key_revoke_body(description: &str, fingerprint: &str) -> String {
    let description = description.trim();
    if description.is_empty() {
        format!(
            "Revoke authorization for device with fingerprint {fingerprint}? This device will need to be re-authorized to connect."
        )
    } else {
        format!(
            "Revoke authorization for \"{description}\" ({fingerprint})? This device will need to be re-authorized to connect."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_tracker_emits_single_debounced_start_and_success() {
        let mut tracker = DnsAnnouncementTracker::default();
        tracker.record_initial(1, false);

        // Non-DNS updates stay silent.
        assert_eq!(
            tracker.transition(1, false, false, Some("peer.local")),
            None
        );

        // First transition into resolving announces start once.
        assert_eq!(
            tracker.transition(1, true, false, Some("peer.local")),
            Some("Resolving hostname peer.local".to_string())
        );

        // Duplicate resolving=true updates are coalesced.
        assert_eq!(tracker.transition(1, true, false, Some("peer.local")), None);

        // Completion with resolved IPs announces success once.
        assert_eq!(
            tracker.transition(1, false, true, Some("peer.local")),
            Some("Resolved hostname peer.local".to_string())
        );

        // Subsequent non-resolving updates stay silent.
        assert_eq!(tracker.transition(1, false, true, Some("peer.local")), None);
    }

    #[test]
    fn dns_tracker_announces_failure_and_handles_missing_hostname() {
        let mut tracker = DnsAnnouncementTracker::default();
        tracker.record_initial(2, false);

        assert_eq!(
            tracker.transition(2, true, false, None),
            Some("Resolving hostname".to_string())
        );
        assert_eq!(
            tracker.transition(2, false, false, None),
            Some("No IP addresses found".to_string())
        );

        assert_eq!(
            tracker.transition(2, true, false, Some("ghost.local")),
            Some("Resolving hostname ghost.local".to_string())
        );
        assert_eq!(
            tracker.transition(2, false, false, Some("ghost.local")),
            Some("No IP addresses found for ghost.local".to_string())
        );
    }

    #[test]
    fn dns_tracker_clears_state_on_remove() {
        let mut tracker = DnsAnnouncementTracker::default();
        tracker.record_initial(3, true);
        tracker.remove(3);

        // After removal, resolving=false does not emit a stale completion.
        assert_eq!(tracker.transition(3, false, true, Some("peer")), None);
    }

    #[test]
    #[ignore = "requires GTK display (run with xvfb-run -a ... -- --ignored --test-threads=1)"]
    fn gtk_widgets_and_status_announcements_work_without_focus_theft() {
        use std::collections::HashSet;
        use std::net::{IpAddr, Ipv4Addr};

        adw::init().expect("libadwaita init");
        gio::resources_register_include!("lan-mouse.gresource")
            .expect("failed to register gresource");

        let window: Window = glib::Object::builder().build();

        let announcer = &window.imp().status_announcer;
        assert_eq!(announcer.accessible_role(), gtk::AccessibleRole::Status);
        assert!(!announcer.can_focus());
        assert!(!announcer.is_focusable());

        #[cfg(feature = "v4_14")]
        assert!(!announcer.is_visible());

        window.show_toast("Hostname copied to clipboard");
        #[cfg(not(feature = "v4_14"))]
        assert_eq!(announcer.text().as_str(), "Hostname copied to clipboard");

        window.show_error_toast("backend error");
        #[cfg(not(feature = "v4_14"))]
        assert_eq!(announcer.text().as_str(), "backend error");

        window.announce_status("backend error", AnnouncementPriority::Polite);
        #[cfg(not(feature = "v4_14"))]
        assert_eq!(announcer.text().as_str(), "backend error");

        assert!(GtkWindowExt::focus(&window).as_ref() != Some(announcer.upcast_ref()));

        // Verify ClientRow spinner binds resolving state cleanly.
        let config = ClientConfig {
            hostname: Some("peer.local".to_string()),
            ..Default::default()
        };
        let state = ClientState::default();
        let client_object = ClientObject::new(1, config.clone(), state.clone());
        let row = ClientRow::new(&client_object);
        row.bind(&client_object);
        assert!(!row.imp().dns_loading_indicator.is_spinning());
        client_object.set_resolving(true);
        assert!(row.imp().dns_loading_indicator.is_spinning());
        client_object.set_resolving(false);
        assert!(!row.imp().dns_loading_indicator.is_spinning());

        // Verify Window DNS transition announcements end-to-end.
        window.new_client(1, config, state);
        let resolving_state = ClientState {
            resolving: true,
            ..Default::default()
        };
        window.update_client_state(1, resolving_state.clone());
        #[cfg(not(feature = "v4_14"))]
        assert_eq!(announcer.text().as_str(), "Resolving hostname peer.local");

        // Duplicate resolving update does not overwrite or re-emit.
        window.update_client_state(1, resolving_state);

        let mut ips = HashSet::new();
        ips.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let resolved_state = ClientState {
            resolving: false,
            ips,
            ..Default::default()
        };
        window.update_client_state(1, resolved_state);
        #[cfg(not(feature = "v4_14"))]
        assert_eq!(announcer.text().as_str(), "Resolved hostname peer.local");
    }

    #[test]
    fn client_delete_body_uses_hostname_when_present() {
        assert_eq!(
            format_client_delete_body(Some("workstation.local")),
            "Delete \"workstation.local\"? This action cannot be undone."
        );
    }

    #[test]
    fn client_delete_body_falls_back_to_unnamed_client() {
        assert_eq!(
            format_client_delete_body(None),
            "Delete \"unnamed client\"? This action cannot be undone."
        );
        assert_eq!(
            format_client_delete_body(Some("   ")),
            "Delete \"unnamed client\"? This action cannot be undone."
        );
    }

    #[test]
    fn key_revoke_body_includes_description_and_fingerprint() {
        let body = format_key_revoke_body("MacBook Pro", "aa:bb:cc:dd");
        assert!(body.contains("MacBook Pro"));
        assert!(body.contains("aa:bb:cc:dd"));
    }

    #[test]
    fn key_revoke_body_handles_empty_description() {
        let body = format_key_revoke_body("  ", "aa:bb:cc:dd");
        assert!(body.contains("aa:bb:cc:dd"));
        assert!(!body.contains("\"\""));
    }

    #[test]
    #[ignore = "requires a graphical display (run under xvfb-run -a)"]
    fn confirm_dialog_configuration_and_responses() {
        use std::rc::Rc;

        adw::init().expect("failed to init libadwaita");

        // 1. Verify Delete Client dialog properties and cancel path
        let parent = adw::Window::builder()
            .title("Lan Mouse")
            .default_width(520)
            .default_height(360)
            .build();
        parent.present();

        let confirmed = Rc::new(Cell::new(0usize));
        let confirmed_clone = Rc::clone(&confirmed);
        let body = format_client_delete_body(Some("workstation.local"));
        let dialog = build_confirm_dialog(
            Some(&parent),
            "Delete Client?",
            &body,
            "Delete",
            move || {
                confirmed_clone.set(confirmed_clone.get() + 1);
            },
        );

        assert!(dialog.is_modal());
        assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
        assert_eq!(dialog.close_response().as_str(), "cancel");
        assert_eq!(
            dialog.response_appearance("confirm"),
            adw::ResponseAppearance::Destructive
        );
        assert_eq!(dialog.response_label("cancel").as_str(), "Cancel");
        assert_eq!(dialog.response_label("confirm").as_str(), "Delete");

        // Cancel must NOT invoke on_confirm
        dialog.response("cancel");
        assert_eq!(confirmed.get(), 0);

        // 2. Verify Revoke Authorization dialog properties and confirm path
        let confirmed_revoke = Rc::new(Cell::new(0usize));
        let confirmed_revoke_clone = Rc::clone(&confirmed_revoke);
        let revoke_body = format_key_revoke_body(
            "MacBook Pro",
            "3f:8a:1c:92:4e:7b:05:a1:c9:e2:84:10:6d:5f:d4:0b",
        );
        let revoke_dialog = build_confirm_dialog(
            Some(&parent),
            "Revoke Authorization?",
            &revoke_body,
            "Revoke",
            move || {
                confirmed_revoke_clone.set(confirmed_revoke_clone.get() + 1);
            },
        );

        assert!(revoke_dialog.is_modal());
        assert_eq!(revoke_dialog.default_response().as_deref(), Some("cancel"));
        assert_eq!(revoke_dialog.close_response().as_str(), "cancel");
        assert_eq!(
            revoke_dialog.response_appearance("confirm"),
            adw::ResponseAppearance::Destructive
        );
        assert_eq!(revoke_dialog.response_label("cancel").as_str(), "Cancel");
        assert_eq!(revoke_dialog.response_label("confirm").as_str(), "Revoke");

        // Confirm invokes callback once, and a second emit is a no-op
        revoke_dialog.response("confirm");
        assert_eq!(confirmed_revoke.get(), 1);
        revoke_dialog.response("confirm");
        assert_eq!(confirmed_revoke.get(), 1);

        parent.close();
    }
}
