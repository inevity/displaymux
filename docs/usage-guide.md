# Osswitch operation and verification

## webOS certificate recovery (2026-11-16)

The TV rejected the legacy signed registration identity with `403 Pairing rejected: blacklisted certificate detected`. The controller now omits that identity and requests alert/settings permissions directly. Existing input mapping and the SQLite pairing database remain unchanged.

The deployed source is this osswitch-candidate checkout, whose host identifiers are controller/left/right; the older desktopimprove/osswitch checkout is incompatible with the live configuration. Build with `cargo build --locked --release --manifest-path tv-multiview/Cargo.toml`; the executable is in the workspace target/release directory. Replace the installed binary atomically and restart the user tv-multiview.service. A new TV approval may be required if its saved authorization changes.

Deployment evidence: cargo check and release build passed. Normal startup logged ssap_registered, ssap_subscribed, ssap_synchronized, and transition to Idle. Tests and deliberate wake cycles were not run, as requested. An initial build from the old checkout failed configuration parsing and was rolled back before deploying this matching source.

This guide describes operation and verification of the edge-switch correction.
The current deployed revision, qualification results and remaining limits are in the
[implementation record](edge_switch_code_correspondence_2026-11-13.md).

## Prepare and deploy

1. Follow [deployment preparation](../deploy/README.md#before-running): configure
   the three hosts, SSH, the native Rust toolchains, Mac Xcode command-line
   tools, and Windows MSVC Build Tools. Keep the real inventory, controller
   token, passwords, and LG pairing database in their ignored local locations.
   Verify Windows SSH key authentication with a fresh connection before removing
   password credentials. Set `ansible_ssh_private_key_file` in the ignored
   inventory, and keep private keys outside the repository. The administrator
   key-file location and ACL requirements are described in
   [Microsoft's OpenSSH key guide](https://learn.microsoft.com/en-us/windows-server/administration/openssh/openssh_keymanagement).
2. Set the controller/left/right assignments and the display input mappings in
   `deploy/group_vars/all.yml`. The playbook generates the matching host
   configurations, services, and native source bundle; editing generated host
   configurations is unnecessary. This integration requires matching build
   revisions on all three hosts, DTLS wire version 2, and controller API version 3.
3. Complete native check/tests before installing this correction. Use the
   existing Ansible deployment route from `deploy/`:

   ```sh
   ansible-playbook -i inventory.ini playbook.yml
   ```

   Group variables load automatically. Native builds and tests run on their
   destination OS; a Linux check cannot compile the Mac/Windows backend paths.
   Do not bypass a failed native check by disabling tests for this rollout.

   On the installation recorded here, the normal Windows module bootstrap is
   still unavailable. The `2aaa20f7` update used the existing Ansible raw
   transport for the Windows native check/tests/build and executable update,
   preserving its configuration, certificate and scheduled supervisor. Linux
   and macOS used the normal playbook. See the [rollout record](edge_switch_code_correspondence_2026-11-13.md#recovery-correction-rollout-at-2aaa20f7)
   for the checks and limits; no PowerShell/runtime installation was required.
4. Complete the one-time external permissions from the deployment guide:
   macOS Accessibility/input permissions, interactive Windows logon, the LG
   pairing key, and the Linux firewall rules. Configuration and service setup
   are already automated by Ansible; OS consent and display pairing remain
   explicit operator steps.

## Switch and return

1. Confirm both peers are connected and report `keyboard_ready` and
   `pointer_ready`. The existing `lan-mouse cli list --json` command includes
   these fields and the peer build identity. The target display must also be
   awake: peer readiness alone does not establish an active video signal.
   Automatic display wake from [the WakeDisplay design](WakeDisplaydesign.md)
   is not implemented. The Mac diagnostic wake used during qualification did
   not change this production limitation.
   Windows also requires an unlocked interactive desktop. An empty account
   password does not establish that state or prevent a later screen lock.
2. Contact the configured outgoing edge, retreat inward, and contact it again
   within the configured double-contact interval. Holding the edge is one
   contact. A topology or capture-registration change restarts this gesture.
3. After switching, the same contact → inward retreat → second contact
   sequence returns from either macOS or Windows to the server. Inactive input
   releases held keys/buttons but retains return authority for that ownership
   visit. Leave/disconnect ends the visit.
4. Emergency release remains separate from the ordinary two-contact policy.
   An explicit native release happens before best-effort network cleanup.

## Read recovery status

Authenticated controller `/status` reports logical keyboard/pointer owners,
`native_capture_local`, `native_capture_fence`, and the phase. Logical server
ownership means remote authorization was revoked; it is not a native release
receipt. `fallback_input_pending` means TV recovery has settled but native input
release is still unconfirmed. The server-role Lan Mouse process reconciles this
through the authenticated internal API at startup, before preparation, after
cleanup, and during idle maintenance. A receipt from an older controller
process or capture generation is rejected.

Use `lan-mouse cli list --json` for current peer connectivity and keyboard/pointer
readiness. The controller's `remote_online` and `peer_readiness` fields contain
observations published during switch preparation and cleanup. Before the first
switch after a controller restart, `observed_at_ms=0` means no observation has
been published, even when the live Lan Mouse peer is ready.

An input injection error retains the exact keys/buttons requiring release.
They are retried before a recreated emulation backend becomes ready. Windows
input-denial and cursor-positioning errors use the existing automatic retry
policy. The cursor-positioning correction `cf1b469` is deployed on all three
hosts as revision `2aaa20f7`, as recorded in
the [implementation record](edge_switch_code_correspondence_2026-11-13.md).
The older `34c3cde8` could remain disabled after a cursor-positioning failure
even after unlock. During a Windows lock/secure-desktop transition, readiness
can remain false until native cursor access and injection become available
again and pending input cleanup succeeds. Unlock Windows normally, wait for
both input capabilities to become ready, then make a fresh two-contact gesture; an earlier
failed Enter is not replayed. Other backend
errors require their existing explicit re-enable operation after the underlying
permission/display problem is resolved: `lan-mouse cli enable-emulation` or
`lan-mouse cli enable-capture`. A failed cleanup must not be interpreted as
successful release merely because the transport is still online.

## Verify a rollout

Check Linux user-unit logs with `journalctl --user -u lan-mouse -u tv-multiview`.
Mac logs are under `~/Library/Logs/lan-mouse*.log`; Windows logs are under
`%LOCALAPPDATA%\lan-mouse\logs`. Confirm the same build revision on every host
before interpreting mixed-host behavior.

Exercise Linux → macOS → Linux and Linux → Windows → Linux, including one
contact held at the edge, an actual inward retreat, repeated re-entry, and a
return after input inactivity. Confirm vertical/horizontal scrolling, release
of a held key/button, and recovery after the shared display activates or its
layout changes. Check both visible behavior and matching lifecycle logs.
After the second outgoing contact, verify `edge intent confirmed` followed by
`preparing switch request` in the Linux log. Repeated `edge intent primed`
without confirmation means the gesture has not reached the controller.
Unlock the Linux desktop before this check: a running service, visible capture
barriers and peer readiness do not establish that a native gesture can reach
the regular desktop while Hyprlock is active. Keep the target Windows desktop
unlocked too; repeated synthetic cursor placement on a locked Linux desktop is
not an end-to-end switching test.

The formal models check specified finite states and interleavings. They do not
prove Quartz/Win32 event delivery, actual displayed TV frames, or unconditional
dependency socket reclamation. A native API accepting an injected key-up is
distinct from observing the application process that key-up.
