use gtk::prelude::*;

pub const PORT_RANGE_ERROR: &str = "Port must be a number between 1 and 65535.";
pub const PORT_EMPTY_ERROR: &str = "Enter a port number between 1 and 65535.";
pub const DESCRIPTION_EMPTY_ERROR: &str = "Enter a device description.";
pub const FINGERPRINT_EMPTY_ERROR: &str = "Enter a SHA-256 certificate fingerprint.";
pub const FINGERPRINT_FORMAT_ERROR: &str =
    "Enter a valid SHA-256 fingerprint (32 colon-separated hex pairs).";

/// Validates a TCP/UDP port string in the range `1..=65535`.
pub fn validate_port(input: &str) -> Result<u16, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PORT_EMPTY_ERROR);
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PORT_RANGE_ERROR);
    }
    match trimmed.parse::<u16>() {
        Ok(port) if port >= 1 => Ok(port),
        _ => Err(PORT_RANGE_ERROR),
    }
}

/// Validates a peer device description (must be non-empty after trimming).
pub fn validate_description(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(DESCRIPTION_EMPTY_ERROR);
    }
    Ok(trimmed.to_owned())
}

/// Validates a colon-separated SHA-256 certificate fingerprint
/// (`32` two-digit hex octets, e.g. `00:11:...:ff`) and returns its
/// canonical lowercase representation.
pub fn validate_fingerprint(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(FINGERPRINT_EMPTY_ERROR);
    }

    let mut count = 0usize;
    for segment in trimmed.split(':') {
        if segment.len() != 2 || !segment.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FINGERPRINT_FORMAT_ERROR);
        }
        count += 1;
    }

    if count != 32 {
        return Err(FINGERPRINT_FORMAT_ERROR);
    }

    Ok(trimmed.to_ascii_lowercase())
}

/// Applies or clears inline validation error styling, error text, and
/// GTK4 accessibility metadata (`described-by` relation and `invalid` state)
/// for an input widget and its paired inline error label.
///
/// If `error_label` is wrapped inside a `gtk::ListBoxRow`, that row's
/// visibility is also toggled so valid resting layouts collapse cleanly.
pub fn set_validation_error<W>(input: &W, error_label: &gtk::Label, error: Option<&str>)
where
    W: IsA<gtk::Widget> + IsA<gtk::Accessible>,
{
    match error {
        Some(message) => {
            input.add_css_class("error");
            error_label.set_text(message);
            error_label.set_visible(true);
            if let Some(row) = error_label.parent().and_downcast::<gtk::ListBoxRow>() {
                row.set_visible(true);
            }
            input.update_relation(&[gtk::accessible::Relation::DescribedBy(&[
                error_label.upcast_ref(),
            ])]);
            input.update_state(&[gtk::accessible::State::Invalid(
                gtk::AccessibleInvalidState::True,
            )]);
        }
        None => {
            input.remove_css_class("error");
            error_label.set_text("");
            error_label.set_visible(false);
            if let Some(row) = error_label.parent().and_downcast::<gtk::ListBoxRow>() {
                row.set_visible(false);
            }
            input.reset_relation(gtk::AccessibleRelation::DescribedBy);
            input.reset_state(gtk::AccessibleState::Invalid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_LOWER_FP: &str = "00:01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:\
                                  10:11:12:13:14:15:16:17:18:19:1a:1b:1c:1d:1e:1f";
    const VALID_UPPER_FP: &str = "00:01:02:03:04:05:06:07:08:09:0A:0B:0C:0D:0E:0F:\
                                  10:11:12:13:14:15:16:17:18:19:1A:1B:1C:1D:1E:1F";

    #[test]
    fn port_accepts_valid_and_boundary_values() {
        assert_eq!(validate_port("1"), Ok(1));
        assert_eq!(validate_port("4242"), Ok(4242));
        assert_eq!(validate_port("65535"), Ok(65535));
        assert_eq!(validate_port("  8080  "), Ok(8080));
    }

    #[test]
    fn port_rejects_empty_and_whitespace() {
        assert_eq!(validate_port(""), Err(PORT_EMPTY_ERROR));
        assert_eq!(validate_port("   "), Err(PORT_EMPTY_ERROR));
    }

    #[test]
    fn port_rejects_zero_and_out_of_range() {
        assert_eq!(validate_port("0"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("65536"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("70000"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("99999999999999999999"), Err(PORT_RANGE_ERROR));
    }

    #[test]
    fn port_rejects_non_numeric_values() {
        assert_eq!(validate_port("abc"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("-1"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("+80"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("42.42"), Err(PORT_RANGE_ERROR));
        assert_eq!(validate_port("42a2"), Err(PORT_RANGE_ERROR));
    }

    #[test]
    fn description_accepts_non_empty_and_trims() {
        assert_eq!(
            validate_description("Work Laptop"),
            Ok("Work Laptop".to_owned())
        );
        assert_eq!(
            validate_description("  Desktop PC  "),
            Ok("Desktop PC".to_owned())
        );
    }

    #[test]
    fn description_rejects_empty_and_whitespace() {
        assert_eq!(validate_description(""), Err(DESCRIPTION_EMPTY_ERROR));
        assert_eq!(validate_description("   \t\n "), Err(DESCRIPTION_EMPTY_ERROR));
    }

    #[test]
    fn fingerprint_accepts_valid_sha256_and_normalizes_lowercase() {
        assert_eq!(
            validate_fingerprint(VALID_LOWER_FP),
            Ok(VALID_LOWER_FP.to_owned())
        );
        assert_eq!(
            validate_fingerprint(VALID_UPPER_FP),
            Ok(VALID_LOWER_FP.to_owned())
        );
        assert_eq!(
            validate_fingerprint(&format!("  {VALID_UPPER_FP}  ")),
            Ok(VALID_LOWER_FP.to_owned())
        );
    }

    #[test]
    fn fingerprint_rejects_empty_and_whitespace() {
        assert_eq!(validate_fingerprint(""), Err(FINGERPRINT_EMPTY_ERROR));
        assert_eq!(validate_fingerprint("   "), Err(FINGERPRINT_EMPTY_ERROR));
    }

    #[test]
    fn fingerprint_rejects_malformed_inputs() {
        // Too few octets (31)
        let short = &VALID_LOWER_FP[..VALID_LOWER_FP.len() - 3];
        assert_eq!(validate_fingerprint(short), Err(FINGERPRINT_FORMAT_ERROR));

        // Too many octets (33)
        let long = format!("{VALID_LOWER_FP}:20");
        assert_eq!(validate_fingerprint(&long), Err(FINGERPRINT_FORMAT_ERROR));

        // Non-hex characters
        let non_hex = VALID_LOWER_FP.replacen("00", "zz", 1);
        assert_eq!(
            validate_fingerprint(&non_hex),
            Err(FINGERPRINT_FORMAT_ERROR)
        );

        // Missing colons (raw 64-char hex)
        let no_colons = VALID_LOWER_FP.replace(':', "");
        assert_eq!(
            validate_fingerprint(&no_colons),
            Err(FINGERPRINT_FORMAT_ERROR)
        );

        // Single-digit segment
        let single_digit = VALID_LOWER_FP.replacen("00", "0", 1);
        assert_eq!(
            validate_fingerprint(&single_digit),
            Err(FINGERPRINT_FORMAT_ERROR)
        );

        // Trailing colon
        let trailing = format!("{VALID_LOWER_FP}:");
        assert_eq!(
            validate_fingerprint(&trailing),
            Err(FINGERPRINT_FORMAT_ERROR)
        );

        // Plain invalid text
        assert_eq!(
            validate_fingerprint("not-a-fingerprint"),
            Err(FINGERPRINT_FORMAT_ERROR)
        );
    }
}
