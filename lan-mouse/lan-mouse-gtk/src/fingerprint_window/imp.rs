use std::sync::OnceLock;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::subclass::InitializingObject;
use gtk::{
    Button, CompositeTemplate, Label, Text,
    glib::{self, clone, subclass::Signal},
    template_callbacks,
};

use crate::validation;

#[derive(CompositeTemplate, Default)]
#[template(resource = "/de/feschber/LanMouse/fingerprint_window.ui")]
pub struct FingerprintWindow {
    #[template_child]
    pub description: TemplateChild<Text>,
    #[template_child]
    pub description_error_label: TemplateChild<Label>,
    #[template_child]
    pub fingerprint: TemplateChild<Text>,
    #[template_child]
    pub fingerprint_error_label: TemplateChild<Label>,
    #[template_child]
    pub confirm_button: TemplateChild<Button>,
}

#[glib::object_subclass]
impl ObjectSubclass for FingerprintWindow {
    const NAME: &'static str = "FingerprintWindow";
    const ABSTRACT: bool = false;

    type Type = super::FingerprintWindow;
    type ParentType = adw::Window;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

#[template_callbacks]
impl FingerprintWindow {
    pub(super) fn validate_inputs(&self) -> Option<(String, String)> {
        let desc_result = validation::validate_description(self.description.text().as_str());
        validation::set_validation_error(
            &*self.description,
            &self.description_error_label,
            desc_result.as_ref().err().copied(),
        );

        let fp_result = validation::validate_fingerprint(self.fingerprint.text().as_str());
        validation::set_validation_error(
            &*self.fingerprint,
            &self.fingerprint_error_label,
            fp_result.as_ref().err().copied(),
        );

        let is_valid = desc_result.is_ok() && fp_result.is_ok();
        self.confirm_button.set_sensitive(is_valid);

        match (desc_result, fp_result) {
            (Ok(desc), Ok(fp)) => Some((desc, fp)),
            _ => None,
        }
    }

    #[template_callback]
    fn handle_confirm(&self, _button: Button) {
        if let Some((desc, fp)) = self.validate_inputs() {
            self.obj().emit_by_name("confirm-clicked", &[&desc, &fp])
        }
    }
}

impl ObjectImpl for FingerprintWindow {
    fn constructed(&self) {
        self.parent_constructed();
        self.description.connect_changed(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.validate_inputs();
            }
        ));
        self.fingerprint.connect_changed(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.validate_inputs();
            }
        ));
        self.validate_inputs();
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("confirm-clicked")
                    .param_types([String::static_type(), String::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for FingerprintWindow {}
impl WindowImpl for FingerprintWindow {}
impl ApplicationWindowImpl for FingerprintWindow {}
impl AdwWindowImpl for FingerprintWindow {}
