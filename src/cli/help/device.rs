//! Help and usage text for device commands under `teal +ssh --devices`.

use super::Help;

const LIST: &str = "list [--hosts|--clients] [--offline] [--json]";
const SHOW: &str = "show <id|host> [--json]";
const HOST: &str = "host [ADDRESS|DEFAULT]...";
const SERVE: &str = "serve [ADDRESS|DEFAULT]...";
const STOP: &str = "stop";
const CHECK_HOST: &str = "check host [--json]";
const CHECK_TARGET: &str = "check <id|host> [--json]";
const SUSPEND: &str = "suspend <id>";
const RESUME: &str = "resume <id>";
const REVOKE: &str = "revoke <id>";
const CONNECT: &str = "connect <id|host> [--id <name>]";
const LOGOUT: &str = "logout <id|host>";
const FORGET: &str = "forget <id|host> [--delete-key --confirm]";
const RESET: &str = "reset <id|host> [--confirm]";
const KEYS_LIST: &str = "keys [list] [--json]";
const KEYS_SHOW: &str = "keys show <id> [--json]";
const KEYS_CREATE_INIT: &str = "keys create <name> [--init-parent]";
const KEYS_CREATE_ADVANCED: &str = "keys create <name> --parent <hex>";
const KEYS_DELETE: &str = "keys delete <id> --confirm";

fn command(signature: &str) -> String {
    format!("+ssh --devices {signature}")
}

fn commands(signatures: &[&str]) -> String {
    signatures
        .iter()
        .map(|signature| command(signature))
        .collect::<Vec<_>>()
        .join("\n")
}

fn usage_lines(signatures: &[&str]) -> String {
    signatures
        .iter()
        .map(|signature| format!("usage: teal +ssh --devices {signature}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Return concise `usage:` lines for the given `+ssh --devices` arguments.
pub(super) fn usage(args: &[&str]) -> String {
    let args = args.strip_prefix(&["--devices"][..]).unwrap_or(args);
    let signatures: &[&str] = match args {
        ["list", ..] => &[LIST],
        ["show", ..] => &[SHOW],
        ["host", ..] => &[HOST],
        ["serve", ..] => &[SERVE],
        ["stop", ..] => &[STOP],
        ["check", "host", ..] => &[CHECK_HOST],
        ["check", ..] => &[CHECK_HOST, CHECK_TARGET],
        ["suspend", ..] => &[SUSPEND],
        ["resume", ..] => &[RESUME],
        ["revoke", ..] => &[REVOKE],
        ["connect", ..] => &[CONNECT],
        ["logout", ..] => &[LOGOUT],
        ["forget", ..] => &[FORGET],
        ["reset", ..] => &[RESET],
        ["keys"] | ["keys", "list", ..] => &[KEYS_LIST],
        ["keys", "show", ..] => &[KEYS_SHOW],
        ["keys", "create", ..] => &[KEYS_CREATE_INIT, KEYS_CREATE_ADVANCED],
        ["keys", "delete", ..] => &[KEYS_DELETE],
        ["keys", ..] => &[
            KEYS_LIST,
            KEYS_SHOW,
            KEYS_CREATE_INIT,
            KEYS_CREATE_ADVANCED,
            KEYS_DELETE,
        ],
        [] => &[LIST],
        _ => &[LIST, "<command> [options]"],
    };
    usage_lines(signatures)
}

pub(super) fn render(h: &mut Help, args: &[&str]) {
    match args {
        [] => overview(h),
        ["list", ..] => list(h),
        ["show", ..] => show(h),
        ["host", ..] => host(h),
        ["serve", ..] => serve(h),
        ["stop", ..] => stop(h),
        ["check"] => check(h),
        ["check", "host", ..] => check_host(h),
        ["check", ..] => check_target(h),
        ["suspend", ..] => simple(h, SUSPEND, "Disconnect a device and block its login."),
        ["resume", ..] => simple(h, RESUME, "Allow the device to log in again."),
        ["revoke", ..] => simple(h, REVOKE, "Permanently remove the enrollment."),
        ["connect", ..] => connect(h),
        ["logout", ..] => simple(
            h,
            LOGOUT,
            "Disconnect this app's panes from the device or host.",
        ),
        ["forget", ..] => forget(h),
        ["reset", ..] => reset(h),
        ["keys"] => keys_overview(h),
        ["keys", "list", ..] => keys_list(h),
        ["keys", "show", ..] => keys_show(h),
        ["keys", "create", ..] => keys_create(h),
        ["keys", "delete", ..] => keys_delete(h),
        ["keys", ..] => keys_overview(h),
        _ => overview(h),
    }
}

fn simple(h: &mut Help, signature: &str, description: &str) {
    h.usage(&command(signature));
    h.text(description);
}

fn overview(h: &mut Help) {
    h.usage(&commands(&[LIST, "<command> [options]"]));
    h.section("Devices:");
    h.annotated("list", "List saved hosts and enrolled clients", "(default)");
    h.row(
        "show <id|host>",
        "Show a device and its certificate fingerprint",
    );
    h.section("On the host:");
    h.row(
        "host [ADDRESS|DEFAULT]...",
        "Listen for devices in the background",
    );
    h.row(
        "serve [ADDRESS|DEFAULT]...",
        "Listen for devices in the foreground",
    );
    h.row("stop", "Stop the local listener and service");
    h.row("check host", "Check the local listener addresses");
    h.row("suspend <id>", "Disconnect a device and block login");
    h.row("resume <id>", "Allow the device to log in again");
    h.row("revoke <id>", "Permanently remove the enrollment");
    h.section("On the client:");
    h.row(
        "check <id|host>",
        "Test device login without opening a shell",
    );
    h.row("connect <id|host>", "Connect to a saved host");
    h.row(
        "logout <id|host>",
        "Disconnect this app's panes from the host",
    );
    h.row(
        "forget <id|host>",
        "Remove the local profile, optionally its key",
    );
    h.row(
        "reset <id|host>",
        "Re-enroll with the pinned host and connect",
    );
    h.section("TPM keys:");
    h.row("keys [list]", "List TPM keys");
    h.row("keys show <id>", "Show a TPM key");
    h.row("keys create <name>", "Prepare a key manually (advanced)");
    h.row("keys delete <id>", "Delete a TPM key (requires --confirm)");
    h.section("List options:");
    filters(h);
    h.note("Run `teal +ssh --devices <command> --help` for options.\n<id> accepts a unique prefix of at least 4 hex digits.");
}

fn list(h: &mut Help) {
    h.usage(&command(LIST));
    h.text("List saved hosts and enrolled clients. Checks reuse live QUIC connections.\nFor a new login, the host records a temporary key.");
    h.section("Options:");
    filters(h);
}

fn filters(h: &mut Help) {
    h.row("--hosts", "Show hosts you connect to");
    h.row("--clients", "Show clients that connect to you");
    h.row("--offline", "Skip host checks");
    h.row("--json", "Print results as JSON");
}

fn show(h: &mut Help) {
    h.usage(&command(SHOW));
    h.text("Show details for a device ID or saved host profile.");
    h.section("Options:");
    h.row("--json", "Print details as JSON");
}

fn host(h: &mut Help) {
    h.usage(&command(HOST));
    h.text("Listen for device enrollments and logins in the background.");
    h.note(
        "ADDRESS is IP[:PORT] (port defaults to 4443) or DEFAULT.\n\
         Bare `host` uses DEFAULT. Repeated host calls add listeners.\n\
         Tokens may mix DEFAULT and explicit addresses.",
    );
}

fn serve(h: &mut Help) {
    h.usage(&command(SERVE));
    h.text("Listen for device enrollments and logins in the foreground.");
    h.note(
        "ADDRESS is IP[:PORT] (port defaults to 4443) or DEFAULT.\n\
         Bare `serve` uses DEFAULT. Tokens may mix DEFAULT and addresses.",
    );
}

fn stop(h: &mut Help) {
    h.usage(&command(STOP));
    h.text("Stop the local listener and service.");
}

fn check(h: &mut Help) {
    h.usage(&commands(&[CHECK_HOST, CHECK_TARGET]));
    h.text("Check the local listener or test a device login.");
    h.section("Options:");
    h.row("--json", "Print the result as JSON");
}

fn check_host(h: &mut Help) {
    h.usage(&command(CHECK_HOST));
    h.text("Show whether the local listener is running and its addresses.");
    h.section("Options:");
    h.row("--json", "Print the result as JSON");
}

fn check_target(h: &mut Help) {
    h.usage(&command(CHECK_TARGET));
    h.text("Test device login without opening a shell.");
    h.section("Options:");
    h.row("--json", "Print the result as JSON");
}

fn connect(h: &mut Help) {
    h.usage(&command(CONNECT));
    h.text("Connect using a device ID or saved host profile.");
    h.section("Options:");
    h.row("--id <name>", "Open or resume a named session");
}

fn forget(h: &mut Help) {
    h.usage(&command(FORGET));
    h.text("Remove the local profile; the TPM key is kept by default.");
    h.section("Options:");
    h.row(
        "--delete-key",
        "Also permanently delete the profile's TPM key",
    );
    h.row("--confirm", "Confirm permanent key deletion");
    h.note("--confirm is required with --delete-key.");
}

fn reset(h: &mut Help) {
    h.usage(&command(RESET));
    h.text("Replace a retired or unknown key and sign in with your password.\nThe host certificate stays pinned. If suspended, ask the host to resume access.");
    h.section("Options:");
    h.row("--confirm", "Skip the confirmation prompt");
}

fn keys_overview(h: &mut Help) {
    h.usage(&commands(&[KEYS_LIST, "keys <command> [options]"]));
    h.text("Manage local TPM keys. Teal creates one per host you enroll with\nand one for your own service.");
    h.section("Commands:");
    h.row("list [--json]", "List TPM keys (default)");
    h.row("show <id> [--json]", "Show one TPM key");
    h.row("create <name>", "Prepare a key manually (advanced)");
    h.row("delete <id> --confirm", "Permanently delete a TPM key");
    h.section("Options:");
    h.row("--json", "Print list or show results as JSON");
    h.note("Run `teal +ssh --devices keys <command> --help` for options.\n<id> accepts a unique prefix of at least 4 hex digits.");
}

fn keys_list(h: &mut Help) {
    h.usage(&command(KEYS_LIST));
    h.text("List local TPM keys.");
    h.section("Options:");
    h.row("--json", "Print keys as JSON");
}

fn keys_show(h: &mut Help) {
    h.usage(&command(KEYS_SHOW));
    h.text("Show details for a TPM key ID.");
    h.section("Options:");
    h.row("--json", "Print details as JSON");
}

fn keys_create(h: &mut Help) {
    h.usage(&commands(&[KEYS_CREATE_INIT, KEYS_CREATE_ADVANCED]));
    h.text("Prepare a key before enrollment. Use a simple host alias or `host`\nfor the local service. Teal normally creates these keys automatically.");
    h.section("Options:");
    h.annotated(
        "--init-parent",
        "Initialize the TPM storage parent",
        "(Linux)",
    );
    h.annotated(
        "--parent <hex>",
        "Use an existing storage parent",
        "(Linux)",
    );
    h.note("Linux wraps new signing keys under a shared storage parent.\nOnly the parent needs a persistent TPM slot.");
}

fn keys_delete(h: &mut Help) {
    h.usage(&command(KEYS_DELETE));
    h.text("Use an ID from `teal +ssh --devices keys`. Forget its profile first.\nDeleting the service key breaks trust for all clients and needs its full ID.");
    h.note("Deleting a wrapped key leaves its shared storage parent intact.\nRevoke the enrollment on the host to invalidate any backup copies.");
    h.section("Options:");
    h.row("--confirm", "Confirm permanent deletion (required)");
}
