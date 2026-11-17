//! The policy axis table. One axis list keeps every frontend in step.

use ovvc_ipc::PolicyView;

/// One row of the read-only policy overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyAxisRow {
    pub axis: &'static str,
    /// The value the guild published.
    pub guild: String,
    /// The member's floor, or `-` when the member has no opinion.
    pub client_floor: String,
    /// The value actually in force.
    pub effective: String,
    /// Whether the client floor raised this axis.
    pub raised: bool,
}

/// One row per axis: guild value, client floor, effective value and whether
/// the floor raised it.
///
/// The axis list lives only here, so adding an axis to [`PolicyView`] cannot
/// leave one frontend showing an incomplete overlay. The debug spelling is the
/// enum variant name, compact enough for a terminal and stable across builds.
pub fn policy_axis_rows(view: &PolicyView) -> Vec<PolicyAxisRow> {
    let guild = &view.guild;
    let floor = &view.client_floor;
    let effective = &view.effective;
    let raised = |axis: &str| view.raised_by_client.iter().any(|name| name == axis);

    macro_rules! axis {
        ($name:literal, $field:ident) => {
            PolicyAxisRow {
                axis: $name,
                guild: format!("{:?}", guild.$field),
                client_floor: floor
                    .$field
                    .map(|value| format!("{value:?}"))
                    .unwrap_or_else(|| "-".to_string()),
                effective: format!("{:?}", effective.$field),
                raised: raised($name),
            }
        };
    }

    vec![
        axis!("discovery", discovery),
        axis!("transport", transport),
        axis!("padding", padding),
        axis!("author_identity", author_identity),
        axis!("timestamps", timestamps),
        axis!("hardware_keys", hardware_keys),
        axis!("plugins", plugins),
    ]
}

#[cfg(test)]
mod tests {
    use ovvc_core::{ClientPolicyFloor, GuildPolicy};
    use ovvc_ipc::PolicyView;

    use super::*;

    #[test]
    fn every_field_has_a_row_and_the_raised_flag_is_carried() {
        let view = PolicyView {
            guild: GuildPolicy::default(),
            client_floor: ClientPolicyFloor::default(),
            effective: GuildPolicy::default(),
            raised_by_client: vec!["transport".to_string()],
        };

        let rows = policy_axis_rows(&view);
        let axes: Vec<_> = rows.iter().map(|row| row.axis).collect();
        assert_eq!(
            axes,
            [
                "discovery",
                "transport",
                "padding",
                "author_identity",
                "timestamps",
                "hardware_keys",
                "plugins",
            ]
        );
        assert!(rows.iter().any(|row| row.axis == "transport" && row.raised));
        assert!(rows.iter().all(|row| row.client_floor == "-"));
        assert_eq!(rows.len(), 7);
    }
}
