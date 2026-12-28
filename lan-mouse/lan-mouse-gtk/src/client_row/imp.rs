use std::cell::RefCell;

use adw::subclass::prelude::*;
use adw::{ActionRow, ComboRow, prelude::*};
use glib::{Binding, subclass::InitializingObject};
use gtk::glib::subclass::Signal;
use gtk::glib::{SignalHandlerId, clone};
use gtk::{Button, CompositeTemplate, Entry, Switch, glib};
use lan_mouse_ipc::Position;
use std::sync::OnceLock;

use crate::client_object::ClientObject;

#[derive(CompositeTemplate, Default)]
#[template(resource = "/de/feschber/LanMouse/client_row.ui")]
pub struct ClientRow {
    #[template_child]
    pub enable_switch: TemplateChild<gtk::Switch>,
    #[template_child]
    pub dns_button: TemplateChild<gtk::Button>,
    #[template_child]
    pub hostname: TemplateChild<gtk::Entry>,
    #[template_child]
    pub port: TemplateChild<gtk::Entry>,
    #[template_child]
    pub position: TemplateChild<ComboRow>,
    #[template_child]
    pub delete_row: TemplateChild<ActionRow>,
    #[template_child]
    pub delete_button: TemplateChild<gtk::Button>,
    #[template_child]
    pub dns_loading_indicator: TemplateChild<gtk::Spinner>,
    pub bindings: RefCell<Vec<Binding>>,
    hostname_change_handler: RefCell<Option<SignalHandlerId>>,
    port_change_handler: RefCell<Option<SignalHandlerId>>,
    position_change_handler: RefCell<Option<SignalHandlerId>>,
    set_state_handler: RefCell<Option<SignalHandlerId>>,
    pub client_object: RefCell<Option<ClientObject>>,
}

#[glib::object_subclass]
impl ObjectSubclass for ClientRow {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "ClientRow";
    const ABSTRACT: bool = false;

    type Type = super::ClientRow;
    type ParentType = adw::ExpanderRow;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

impl ObjectImpl for ClientRow {
    fn constructed(&self) {
        self.parent_constructed();
        self.delete_button.connect_clicked(clone!(
            #[weak(rename_to = row)]
            self,
            move |button| {
                row.handle_client_delete(button);
            }
        ));
        let handler = self.hostname.connect_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |entry| {
                row.handle_hostname_changed(entry);
            }
        ));
        self.hostname_change_handler.replace(Some(handler));
        let handler = self.port.connect_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |entry| {
                row.handle_port_changed(entry);
            }
        ));
        self.port_change_handler.replace(Some(handler));
        let handler = self.position.connect_selected_notify(clone!(
            #[weak(rename_to = row)]
            self,
            move |position| {
                row.handle_position_changed(position);
            }
        ));
        self.position_change_handler.replace(Some(handler));
        let handler = self.enable_switch.connect_state_set(clone!(
            #[weak(rename_to = row)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |switch, state| {
                row.handle_activate_switch(state, switch);
                glib::Propagation::Proceed
            }
        ));
        self.set_state_handler.replace(Some(handler));
    }

    fn signals() -> &'static [glib::subclass::Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("request-activate")
                    .param_types([bool::static_type()])
                    .build(),
                Signal::builder("request-delete").build(),
                Signal::builder("request-dns").build(),
                Signal::builder("request-hostname-change")
                    .param_types([String::static_type()])
                    .build(),
                Signal::builder("request-port-change")
                    .param_types([u32::static_type()])
                    .build(),
                Signal::builder("request-position-change")
                    .param_types([u32::static_type()])
                    .build(),
            ]
        })
    }
}

#[gtk::template_callbacks]
impl ClientRow {
    #[template_callback]
    fn handle_activate_switch(&self, state: bool, _switch: &Switch) -> bool {
        self.obj().emit_by_name::<()>("request-activate", &[&state]);
        true // dont run default handler
    }

    #[template_callback]
    fn handle_request_dns(&self, _: &Button) {
        self.obj().emit_by_name::<()>("request-dns", &[]);
    }

    #[template_callback]
    fn handle_client_delete(&self, _button: &Button) {
        self.obj().emit_by_name::<()>("request-delete", &[]);
    }

    fn handle_port_changed(&self, port_entry: &Entry) {
        if let Ok(port) = port_entry.text().parse::<u16>() {
            self.obj()
                .emit_by_name::<()>("request-port-change", &[&(port as u32)]);
        }
    }

    fn handle_hostname_changed(&self, hostname_entry: &Entry) {
        self.obj()
            .emit_by_name::<()>("request-hostname-change", &[&hostname_entry.text()]);
    }

    fn handle_position_changed(&self, position: &ComboRow) {
        self.obj()
            .emit_by_name("request-position-change", &[&position.selected()])
    }

    pub(super) fn set_hostname(&self, hostname: Option<String>) {
        let position = self.hostname.position();
        let handler = self.hostname_change_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.hostname.block_signal(handler);
        self.client_object
            .borrow_mut()
            .as_mut()
            .expect("client object")
            .set_property("hostname", hostname);
        self.hostname.unblock_signal(handler);
        self.hostname.set_position(position);
    }

    pub(super) fn set_port(&self, port: u16) {
        let position = self.port.position();
        let handler = self.port_change_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.port.block_signal(handler);
        self.client_object
            .borrow_mut()
            .as_mut()
            .expect("client object")
            .set_port(port as u32);
        self.port.unblock_signal(handler);
        self.port.set_position(position);
    }

    pub(super) fn set_pos(&self, pos: Position) {
        let handler = self.position_change_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.position.block_signal(handler);
        self.client_object
            .borrow_mut()
            .as_mut()
            .expect("client object")
            .set_position(pos.to_string());
        self.position.unblock_signal(handler);
    }

    pub(super) fn set_active(&self, active: bool) {
        let handler = self.set_state_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.enable_switch.block_signal(handler);
        self.client_object
            .borrow_mut()
            .as_mut()
            .expect("client object")
            .set_active(active);
        self.enable_switch.unblock_signal(handler);
    }

    pub(super) fn set_dns_state(&self, resolved: bool) {
        let ips = self
            .client_object
            .borrow()
            .as_ref()
            .map(|co| co.ips())
            .unwrap_or_default();
        let (icon_name, accessible_label, accessible_description, tooltip_text) =
            dns_status_presentation(resolved, &ips);

        self.dns_button.set_icon_name(icon_name);
        if resolved {
            self.dns_button.remove_css_class("warning");
            self.dns_button.add_css_class("success");
        } else {
            self.dns_button.remove_css_class("success");
            self.dns_button.add_css_class("warning");
        }
        self.dns_button.update_property(&[
            gtk::accessible::Property::Label(accessible_label),
            gtk::accessible::Property::Description(&accessible_description),
        ]);
        self.dns_button.set_tooltip_text(Some(&tooltip_text));
    }
}

pub(super) fn dns_status_presentation(
    resolved: bool,
    ips: &[String],
) -> (&'static str, &'static str, String, String) {
    let (icon_name, accessible_label) = if resolved {
        ("network-wired-symbolic", "DNS resolved, refresh host")
    } else {
        (
            "network-wired-disconnected-symbolic",
            "DNS unresolved, resolve host",
        )
    };

    let (accessible_description, tooltip_text) = if !resolved || ips.is_empty() {
        (
            "No IP addresses associated with this client".to_string(),
            "no ip addresses associated with this client".to_string(),
        )
    } else {
        (format!("Resolved IPs: {}", ips.join(", ")), ips.join("\n"))
    };

    (
        icon_name,
        accessible_label,
        accessible_description,
        tooltip_text,
    )
}

impl WidgetImpl for ClientRow {}
impl BoxImpl for ClientRow {}
impl ListBoxRowImpl for ClientRow {}
impl PreferencesRowImpl for ClientRow {}
impl ExpanderRowImpl for ClientRow {}

#[cfg(test)]
mod tests {
    use super::dns_status_presentation;

    #[test]
    fn unresolved_empty_ips() {
        let (icon, label, description, tooltip) = dns_status_presentation(false, &[]);
        assert_eq!(icon, "network-wired-disconnected-symbolic");
        assert_eq!(label, "DNS unresolved, resolve host");
        assert_eq!(description, "No IP addresses associated with this client");
        assert_eq!(tooltip, "no ip addresses associated with this client");
    }

    #[test]
    fn resolved_single_ip() {
        let ips = vec!["192.168.1.10".to_string()];
        let (icon, label, description, tooltip) = dns_status_presentation(true, &ips);
        assert_eq!(icon, "network-wired-symbolic");
        assert_eq!(label, "DNS resolved, refresh host");
        assert_eq!(description, "Resolved IPs: 192.168.1.10");
        assert_eq!(tooltip, "192.168.1.10");
    }

    #[test]
    fn resolved_multiple_ips() {
        let ips = vec!["192.168.1.10".to_string(), "fe80::1".to_string()];
        let (icon, label, description, tooltip) = dns_status_presentation(true, &ips);
        assert_eq!(icon, "network-wired-symbolic");
        assert_eq!(label, "DNS resolved, refresh host");
        assert_eq!(description, "Resolved IPs: 192.168.1.10, fe80::1");
        assert_eq!(tooltip, "192.168.1.10\nfe80::1");
    }

    #[test]
    fn resolved_with_empty_ips_falls_back_to_no_ips_text() {
        let (icon, label, description, tooltip) = dns_status_presentation(true, &[]);
        assert_eq!(icon, "network-wired-symbolic");
        assert_eq!(label, "DNS resolved, refresh host");
        assert_eq!(description, "No IP addresses associated with this client");
        assert_eq!(tooltip, "no ip addresses associated with this client");
    }
}
