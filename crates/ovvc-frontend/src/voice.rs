//! Voice-call labels and bracketed markers shared by the frontends.

use ovvc_control::{CallTopology, VoiceMemberState};
use ovvc_core::AuthorId;
use ovvc_core::HubPolicy;

/// The largest fully connected call under the automatic scope. Re-exported
/// from the media crate so the frontends cannot drift from the election rule.
pub use ovvc_media::MESH_LIMIT as VOICE_CAPACITY;

/// The signalled call topology.
pub fn topology_label(topology: &CallTopology) -> &'static str {
    match topology {
        CallTopology::Mesh => "mesh",
        CallTopology::Star { .. } => "star",
    }
}

/// The media path that is actually running, with the key rule that goes with
/// it. A star that lets the hub decrypt keys only leaf-to-hub pairs. A star
/// with a pairwise or ciphertext-only policy still keys every pair, and the
/// label must not claim otherwise.
pub fn media_label(topology: &CallTopology, hub_policy: HubPolicy) -> String {
    let key_rule = if topology.hub().is_some() && hub_policy.can_decrypt() {
        "keys leaf->hub"
    } else {
        "keys all-pairs"
    };
    match topology {
        CallTopology::Mesh => format!("media mesh · {key_rule}"),
        CallTopology::Star { leaves, .. } => {
            let noun = if leaves.len() == 1 { "leaf" } else { "leaves" };
            format!("media star · {} {noun} · {key_rule}", leaves.len())
        }
    }
}

/// The bracketed state markers for one member, in a stable ASCII order.
pub fn member_markers(state: VoiceMemberState) -> String {
    let mut markers = String::new();
    if state.speaking {
        markers.push_str("[spk]");
    }
    if state.muted {
        append_marker(&mut markers, "[mute]");
    }
    if state.deafened {
        append_marker(&mut markers, "[deaf]");
    }
    if state.push_to_talk {
        append_marker(&mut markers, "[ptt]");
    }
    markers
}

/// Append one bracketed marker, separated from any existing marker by a space.
pub fn append_marker(markers: &mut String, marker: &str) {
    if !markers.is_empty() {
        markers.push(' ');
    }
    markers.push_str(marker);
}

/// The coordinator markers for one member: `[hub]` on the elected media hub,
/// `[master]` on the coordinator of a mesh or direct call, and `[backup]` on
/// the standby. A hub or master that is also the backup carries both markers.
pub fn role_markers(
    hub: Option<AuthorId>,
    master: Option<AuthorId>,
    backup: Option<AuthorId>,
    author: AuthorId,
) -> Vec<&'static str> {
    let mut markers = Vec::new();
    if hub == Some(author) {
        markers.push("[hub]");
    } else if master == Some(author) {
        markers.push("[master]");
    }
    if backup == Some(author) {
        markers.push("[backup]");
    }
    markers
}

#[cfg(test)]
mod tests {
    use ovvc_core::Identity;

    use super::*;

    fn author(seed: u8) -> AuthorId {
        Identity::from_seed([seed; 32]).author_id()
    }

    #[test]
    fn the_mesh_limit_is_re_exported() {
        assert_eq!(VOICE_CAPACITY, 6);
        assert_eq!(VOICE_CAPACITY, ovvc_media::MESH_LIMIT);
    }

    #[test]
    fn markers_are_bracketed_and_ordered() {
        assert_eq!(member_markers(VoiceMemberState::default()), "");
        assert_eq!(
            member_markers(VoiceMemberState {
                speaking: true,
                ..VoiceMemberState::default()
            }),
            "[spk]"
        );
        assert_eq!(
            member_markers(VoiceMemberState {
                speaking: true,
                muted: true,
                deafened: true,
                push_to_talk: true,
                video: true,
                screen_share: true,
            }),
            "[spk] [mute] [deaf] [ptt]"
        );
    }

    #[test]
    fn a_star_names_the_shipped_forwarding_path() {
        let hub = author(1);
        let leaves = vec![author(2), author(3)];
        let star = CallTopology::Star {
            hub,
            leaves: leaves.clone(),
        };
        assert_eq!(topology_label(&star), "star");
        assert_eq!(
            media_label(&star, HubPolicy::elected()),
            "media star · 2 leaves · keys leaf->hub"
        );

        let single = CallTopology::Star {
            hub,
            leaves: vec![author(2)],
        };
        assert_eq!(
            media_label(&single, HubPolicy::elected()),
            "media star · 1 leaf · keys leaf->hub"
        );
        // A ciphertext-only hub forwards without decrypting, so the peers key
        // every pair and the label must say so.
        assert_eq!(
            media_label(&star, HubPolicy::pairwise()),
            "media star · 2 leaves · keys all-pairs"
        );

        let mesh = CallTopology::Mesh;
        assert_eq!(topology_label(&mesh), "mesh");
        assert_eq!(
            media_label(&mesh, HubPolicy::elected()),
            "media mesh · keys all-pairs"
        );
    }

    #[test]
    fn roles_mark_hub_master_and_backup() {
        let hub = author(1);
        let backup = author(2);
        let member = author(3);

        assert_eq!(
            role_markers(Some(hub), Some(hub), Some(backup), hub),
            ["[hub]"]
        );
        assert_eq!(
            role_markers(None, Some(member), Some(backup), member),
            ["[master]"],
            "a mesh or direct call still marks its coordinator"
        );
        assert_eq!(
            role_markers(Some(hub), Some(hub), Some(backup), backup),
            ["[backup]"]
        );
        assert_eq!(
            role_markers(Some(hub), Some(hub), Some(backup), member),
            Vec::<&'static str>::new()
        );
        assert_eq!(
            role_markers(None, Some(member), Some(member), member),
            ["[master]", "[backup]"],
            "the standby can also coordinate a mesh"
        );
    }
}
