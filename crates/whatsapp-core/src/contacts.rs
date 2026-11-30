//! A contact as app-state sync describes it, before an app stores it.

use whatsapp_rust::prelude::{Jid, wa};

/// Names and numbers one contact sync carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactRecord {
    /// As WhatsApp addressed the contact.
    pub jid: String,
    /// Their phone number, when the sync carried one.
    pub phone_number: Option<String>,
    /// Their LID, when the sync carried one.
    pub lid: Option<String>,
    /// The address-book name.
    pub full_name: Option<String>,
    /// The address-book first name.
    pub first_name: Option<String>,
    /// A WhatsApp username.
    pub username: Option<String>,
}

/// The contact `action` saves for `jid`.
#[must_use]
pub fn saved_contact(jid: &Jid, action: &wa::sync_action_value::ContactAction) -> ContactRecord {
    let number = |jid: &Jid| jid.server.is_pn_family().then(|| jid.user.to_string());
    let lid = |jid: &Jid| jid.server.is_lid_family().then(|| jid.user.to_string());
    let other = |field: &Option<String>| field.as_deref().and_then(|jid| jid.parse::<Jid>().ok());
    let (pn_jid, lid_jid) = (other(&action.pn_jid), other(&action.lid_jid));
    ContactRecord {
        jid: jid.to_string(),
        phone_number: number(jid).or_else(|| pn_jid.as_ref().and_then(number)),
        lid: lid(jid).or_else(|| lid_jid.as_ref().and_then(lid)),
        full_name: filled(action.full_name.as_deref()),
        first_name: filled(action.first_name.as_deref()),
        username: filled(action.username.as_deref()),
    }
}

fn filled(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(full_name: &str, pn_jid: Option<&str>) -> wa::sync_action_value::ContactAction {
        let mut action = wa::sync_action_value::ContactAction::default();
        action.full_name = Some(full_name.to_owned());
        action.first_name = Some("  ".to_owned());
        action.pn_jid = pn_jid.map(str::to_owned);
        action
    }

    fn jid(value: &str) -> Jid {
        value.parse().unwrap()
    }

    #[test]
    fn a_contact_takes_its_number_from_its_jid_or_else_from_its_pn_jid() {
        let saved = saved_contact(&jid("447700900123@s.whatsapp.net"), &action("Ada", None));
        assert_eq!(saved.phone_number.as_deref(), Some("447700900123"));
        assert_eq!(saved.lid, None);
        assert_eq!(saved.full_name.as_deref(), Some("Ada"));
        assert_eq!(saved.first_name, None, "a blank name counts as none");

        let saved = saved_contact(
            &jid("100000012345678@lid"),
            &action("Grace", Some("15550001@s.whatsapp.net")),
        );
        assert_eq!(saved.phone_number.as_deref(), Some("15550001"));
        assert_eq!(saved.lid.as_deref(), Some("100000012345678"));

        let saved = saved_contact(&jid("100000012345679@lid"), &action("Linus", None));
        assert_eq!(saved.phone_number, None);
        assert_eq!(saved.lid.as_deref(), Some("100000012345679"));
    }
}
