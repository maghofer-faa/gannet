//! Which setting a refused `UpdateSettings` is about, so a client can show
//! the agent's message next to that field.
//!
//! The agent refuses with `INVALID_ARGUMENT` and its message as usual, and
//! adds the field in the status metadata under [`FIELD_KEY`]. A client that
//! does not look for it still gets the message.

use tonic::Status;
use tonic::metadata::MetadataValue;

/// Status metadata key naming the refused setting.
pub const FIELD_KEY: &str = "gannet-setting";

/// One setting in an `AgentSettings` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingField {
    /// `listen`.
    Listen,
    /// `exports[i]`, counted in the request as sent.
    Export(usize),
    /// `allowed_users[i]`, counted in the request as sent.
    AllowedUser(usize),
    /// `device_name`.
    DeviceName,
}

impl SettingField {
    /// The status that refuses this field with `message`.
    pub fn refuse(self, message: impl Into<String>) -> Status {
        let mut status = Status::invalid_argument(message);
        let value = MetadataValue::try_from(self.encode()).expect("an ASCII field name");
        status.metadata_mut().insert(FIELD_KEY, value);
        status
    }

    /// The field a refusal names, if it names one.
    pub fn of(status: &Status) -> Option<Self> {
        let text = status.metadata().get(FIELD_KEY)?.to_str().ok()?;
        Self::parse(text)
    }

    fn encode(self) -> String {
        match self {
            Self::Listen => "listen".to_owned(),
            Self::DeviceName => "device_name".to_owned(),
            Self::Export(i) => format!("export/{i}"),
            Self::AllowedUser(i) => format!("allowed_user/{i}"),
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "listen" => return Some(Self::Listen),
            "device_name" => return Some(Self::DeviceName),
            _ => {}
        }
        let (kind, index) = text.split_once('/')?;
        let index = index.parse().ok()?;
        match kind {
            "export" => Some(Self::Export(index)),
            "allowed_user" => Some(Self::AllowedUser(index)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_carries_its_field() {
        for f in [
            SettingField::Listen,
            SettingField::Export(3),
            SettingField::AllowedUser(0),
            SettingField::DeviceName,
        ] {
            let status = f.refuse("no");
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            assert_eq!(status.message(), "no");
            assert_eq!(SettingField::of(&status), Some(f));
        }
        assert_eq!(SettingField::of(&Status::invalid_argument("no")), None);
        assert_eq!(SettingField::parse("export/x"), None);
        assert_eq!(SettingField::parse("colour/1"), None);
    }
}
