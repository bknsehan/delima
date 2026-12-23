//! Native system-package transactions through the privileged transaction
//! service. The service is the only component with write access to the pacman
//! database; Library resolves, shows and confirms the plan it returns.

use gtk::{gio, glib, prelude::*};

use super::*;

const BUS_NAME: &str = "io.delima.Library";
const OBJECT_PATH: &str = "/io/delima/Library";
const INTERFACE: &str = "io.delima.Library.Transaction";
/// Preparing may refresh sync databases and download; committing downloads and
/// runs scriptlets and hooks.
const CALL_TIMEOUT_MS: i32 = 30 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Op {
    pub kind: String,
    pub name: String,
    pub old_version: String,
    pub new_name: String,
    pub new_version: String,
    pub repo: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct Review {
    pub token: String,
    pub digest: String,
    pub operations: Vec<Op>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Empty,
    Cancelled,
    Changed,
}

fn proxy() -> Result<gio::DBusProxy, String> {
    gio::DBusProxy::for_bus_sync(
        gio::BusType::System,
        gio::DBusProxyFlags::NONE,
        None,
        BUS_NAME,
        OBJECT_PATH,
        INTERFACE,
        None::<&gio::Cancellable>,
    )
    .map_err(|e| {
        format!("The system package service is unavailable. Start delima-library-txd. {e}")
    })
}

fn call(
    proxy: &gio::DBusProxy,
    method: &str,
    parameters: Option<&glib::Variant>,
) -> Result<glib::Variant, String> {
    proxy
        .call_sync(
            method,
            parameters,
            gio::DBusCallFlags::NONE,
            CALL_TIMEOUT_MS,
            None::<&gio::Cancellable>,
        )
        .map_err(|e| format!("{method} failed: {e}"))
}

pub fn parse_plan(text: &str) -> Vec<Op> {
    text.lines()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 7
                || !matches!(
                    fields[0],
                    "add" | "upgrade" | "downgrade" | "reinstall" | "replace" | "remove"
                )
            {
                return None;
            }
            let mut op = Op {
                kind: fields[0].into(),
                name: fields[1].into(),
                old_version: fields[2].into(),
                new_name: fields[3].into(),
                new_version: fields[4].into(),
                repo: fields[5].into(),
                reason: fields[6].into(),
            };
            if op.kind == "add" {
                op.old_version.clear();
            }
            Some(op)
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

fn section(title: &str, rows: &[String]) -> Vec<String> {
    let mut lines = vec![title.to_owned()];
    if rows.is_empty() {
        lines.push("  None".into());
    } else {
        lines.extend(rows.iter().map(|row| format!("  {row}")));
    }
    lines.push(String::new());
    lines
}

/// The reviewed plan, grouped so additions, upgrades, replacements and
/// removals are each explicit before the user confirms.
pub fn review_text(review: &Review, mode: &str) -> String {
    let count = review.operations.len();
    let mut additions = Vec::new();
    let mut upgrades = Vec::new();
    let mut downgrades = Vec::new();
    let mut reinstalls = Vec::new();
    let mut replacements = Vec::new();
    let mut removals = Vec::new();
    for op in &review.operations {
        match op.kind.as_str() {
            "add" => additions.push(if op.reason == "dependency" {
                format!("{} {} · {} (dependency)", op.name, op.new_version, op.repo)
            } else {
                format!("{} {} · {}", op.name, op.new_version, op.repo)
            }),
            "upgrade" => upgrades.push(format!(
                "{} {} → {} · {}",
                op.name, op.old_version, op.new_version, op.repo
            )),
            "downgrade" => downgrades.push(format!(
                "{} {} → {} · {}",
                op.name, op.old_version, op.new_version, op.repo
            )),
            "reinstall" => reinstalls.push(format!("{} {} · {}", op.name, op.old_version, op.repo)),
            "replace" => replacements.push(format!(
                "{} {} → {} {} · {}",
                op.name, op.old_version, op.new_name, op.new_version, op.repo
            )),
            "remove" => {
                let mut label = format!("{} {}", op.name, op.old_version);
                if op.reason != "-" && !op.reason.is_empty() {
                    label.push_str(&format!(
                        " · Optional features may stop working in {}",
                        op.reason
                    ));
                }
                removals.push(label);
            }
            _ => {}
        }
    }
    let risk = if mode == "remove" {
        if review.operations.iter().any(|op| op.reason != "-") {
            "At risk · Other packages use optional features from this package."
        } else {
            "No dependency conflicts detected. Removing a system component can still affect your desktop."
        }
    } else if !replacements.is_empty() || !removals.is_empty() || !downgrades.is_empty() {
        "At risk · Installed packages will be replaced, removed or downgraded. Check the list below."
    } else {
        "No package dependency conflicts detected during resolution."
    };
    let mut lines = vec![
        risk.to_owned(),
        String::new(),
        format!(
            "{count} resolved change{} for the system.",
            if count == 1 { "" } else { "s" }
        ),
        String::new(),
    ];
    lines.extend(section("Additions", &additions));
    lines.extend(section("Upgrades", &upgrades));
    if !downgrades.is_empty() {
        lines.extend(section("Downgrades", &downgrades));
    }
    if !reinstalls.is_empty() {
        lines.extend(section("Reinstalls", &reinstalls));
    }
    lines.extend(section("Replacements", &replacements));
    lines.extend(section("Removals", &removals));
    lines.push(if mode == "remove" {
        "Only the requested package will be removed. Dependencies will stay installed.".into()
    } else if mode == "upgrade" {
        "Sync databases were refreshed and consumed by this full system upgrade.".into()
    } else {
        "Selected packages resolve together with any pending system upgrade.".into()
    });
    lines.push("Package signatures, pacman configuration and hooks stay in effect.".into());
    if !review.digest.is_empty() {
        let digest: String = review.digest.chars().take(12).collect();
        lines.push(format!("Reviewed plan digest {digest}"));
    }
    lines.join("\n")
}

// sd-bus returns a single struct. GIO wraps all output arguments in an
// outer tuple, so Prepare has type ((sssss)) and Commit has type ((ss)).
fn decode_prepare(reply: &glib::Variant) -> Result<Option<Review>, String> {
    type Fields = (String, String, String, String, String);
    let ((status, token, digest, _state, plan),) = reply
        .get::<(Fields,)>()
        .ok_or_else(|| format!("Unexpected Prepare reply type {}", reply.type_()))?;
    match status.as_str() {
        "ok" => Ok(Some(Review {
            token,
            digest,
            operations: parse_plan(&plan),
        })),
        "empty" => Ok(None),
        _ => Err(if !token.is_empty() {
            token
        } else if !plan.is_empty() {
            plan
        } else {
            format!("Transaction prepare failed ({status}).")
        }),
    }
}

fn decode_commit(reply: &glib::Variant) -> Result<Outcome, String> {
    let ((status, message),) = reply
        .get::<((String, String),)>()
        .ok_or_else(|| format!("Unexpected Commit reply type {}", reply.type_()))?;
    match status.as_str() {
        "ok" => Ok(Outcome::Applied),
        "changed" | "expired" => Ok(Outcome::Changed),
        _ => Err(message),
    }
}

fn cancel(proxy: &gio::DBusProxy, token: &str) -> Result<(), String> {
    call(proxy, "Cancel", Some(&(token,).to_variant()))?;
    Ok(())
}

fn prepare(
    proxy: &gio::DBusProxy,
    mode: &str,
    packages: &[String],
) -> Result<Option<Review>, String> {
    let reply = call(proxy, "Prepare", Some(&(mode, packages).to_variant()))?;
    let review = decode_prepare(&reply)?;
    // Never offer Apply for a partially decoded plan.
    if let Some(review) = &review
        && review.operations.is_empty()
    {
        cancel(proxy, &review.token)?;
        return Err(
            "The package service returned an incomplete review. Nothing was applied.".into(),
        );
    }
    Ok(review)
}

/// One reviewed transaction. A changed plan returns to review with the newly
/// resolved plan instead of applying anything.
pub async fn run(
    ui: &Rc<Library>,
    mode: &'static str,
    packages: Vec<String>,
) -> Result<Outcome, String> {
    // The service binds a review to the unique D-Bus sender. Keep this
    // connection alive across the dialog, including cancellation and retries.
    let service = gio::spawn_blocking(proxy)
        .await
        .map_err(|_| "Could not connect to the package service")??;
    for attempt in 0..3 {
        if attempt > 0 {
            ui.set_progress("The resolved plan changed. Reviewing the new plan…");
        }
        let request = packages.clone();
        let client = service.clone();
        let prepared = gio::spawn_blocking(move || prepare(&client, mode, &request))
            .await
            .map_err(|_| "Package preparation stopped unexpectedly")?;
        let review = match prepared? {
            Some(review) => review,
            None => return Ok(Outcome::Empty),
        };
        if review.operations.is_empty()
            || (mode == "remove"
                && (review.operations.len() != 1
                    || review.operations[0].kind != "remove"
                    || packages.first() != Some(&review.operations[0].name)))
        {
            let token = review.token;
            let _ = gio::spawn_blocking(move || cancel(&service, &token)).await;
            return Err("Unexpected package plan. Nothing was approved.".into());
        }
        let title = if mode == "remove" {
            "Review system package removal"
        } else if mode == "upgrade" {
            "Review system upgrade"
        } else {
            "Review system packages"
        };
        if !operation::ask(
            ui,
            title,
            &review_text(&review, mode),
            Some(if mode == "remove" { "Remove" } else { "Apply" }),
        ) {
            let token = review.token.clone();
            gio::spawn_blocking(move || cancel(&service, &token))
                .await
                .map_err(|_| "Could not cancel the review")??;
            return Ok(Outcome::Cancelled);
        }
        let token = review.token.clone();
        ui.set_progress(if mode == "remove" {
            "Removing reviewed system package…"
        } else {
            "Downloading and applying reviewed system packages…"
        });
        let client = service.clone();
        let committed = gio::spawn_blocking(move || {
            let reply = call(&client, "Commit", Some(&(token,).to_variant()))?;
            decode_commit(&reply)
        })
        .await
        .map_err(|_| "Package transaction stopped unexpectedly")??;
        match committed {
            Outcome::Applied => return Ok(Outcome::Applied),
            Outcome::Changed => continue,
            other => return Ok(other),
        }
    }
    Ok(Outcome::Changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "add\tlab-app\t-\tlab-app\t1-1\tlab\texplicit\n\
                        add\tlab-dep\t-\tlab-dep\t2-1\tlab\tdependency\n\
                        upgrade\tlab-base\t1-1\tlab-base\t2-1\tlab\t-\n\
                        replace\told-desktop\t1-1\tnew-desktop\t3-1\tlab\t-\n\
                        remove\tlab-unrelated\t1-1\t-\t-\t-\t-\n";

    #[test]
    fn service_structs_decode_with_the_gio_output_tuple() {
        let reply = (("ok", "review", "digest", "state", PLAN),).to_variant();
        assert_eq!(reply.type_().as_str(), "((sssss))");
        let review = decode_prepare(&reply).unwrap().unwrap();
        assert_eq!(review.token, "review");
        assert_eq!(review.operations.len(), 5);
        let empty = (("empty", "No pending changes.", "", "", ""),).to_variant();
        assert!(decode_prepare(&empty).unwrap().is_none());
        let busy = (("busy", "Waiting for review", "", "", ""),).to_variant();
        assert_eq!(decode_prepare(&busy).unwrap_err(), "Waiting for review");
        for (status, outcome) in [
            ("ok", Outcome::Applied),
            ("changed", Outcome::Changed),
            ("expired", Outcome::Changed),
        ] {
            let reply = ((status, "message"),).to_variant();
            assert_eq!(decode_commit(&reply), Ok(outcome));
        }
        assert_eq!(
            decode_commit(&(("error", "Download failed"),).to_variant()),
            Err("Download failed".into())
        );
    }

    #[test]
    #[ignore = "requires installed Library service, sends an empty selection only"]
    fn installed_service_reports_empty_install_selection() {
        let service = proxy().unwrap();
        assert_eq!(
            prepare(&service, "install", &[]).unwrap_err(),
            "No packages were selected."
        );
    }

    #[test]
    fn plan_rows_keep_every_resolved_kind() {
        let ops = parse_plan(PLAN);
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[0].kind, "add");
        assert!(ops[0].old_version.is_empty());
        assert_eq!(ops[1].reason, "dependency");
        assert!(parse_plan(&format!("{PLAN}malformed")).is_empty());
        assert!(parse_plan(&PLAN.replace("add", "unknown")).is_empty());
        assert_eq!(parse_plan("not a plan").len(), 0);
        assert_eq!(parse_plan("add\tonly\tthree\tfields").len(), 0);
    }

    #[test]
    fn review_lists_additions_upgrades_replacements_and_removals() {
        let review = Review {
            operations: parse_plan(PLAN),
            ..Default::default()
        };
        let text = review_text(&review, "upgrade");
        for expected in [
            "5 resolved changes for the system.",
            "Additions\n  lab-app 1-1 · lab\n  lab-dep 2-1 · lab (dependency)",
            "Upgrades\n  lab-base 1-1 → 2-1 · lab",
            "Replacements\n  old-desktop 1-1 → new-desktop 3-1 · lab",
            "Removals\n  lab-unrelated 1-1",
            "full system upgrade",
            "hooks stay in effect",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
    }

    #[test]
    fn risk_text_distinguishes_removal_and_install_plans() {
        let mut review = Review {
            operations: parse_plan("remove\tcodec\t1-1\t-\t-\t-\tplayer"),
            ..Default::default()
        };
        let warning = review_text(&review, "remove");
        assert!(warning.starts_with("At risk"));
        assert!(warning.contains("Optional features may stop working in player"));
        assert!(!warning.contains("system upgrade"));
        review.operations[0].reason = "-".into();
        assert!(review_text(&review, "remove").starts_with("No dependency conflicts"));
        review.operations = parse_plan(PLAN);
        assert!(review_text(&review, "install").starts_with("At risk"));
    }

    #[test]
    fn empty_sections_are_stated_not_hidden() {
        let review = Review {
            operations: parse_plan("upgrade\tgtk4\t4.1-1\tgtk4\t4.2-1\textra\t-\n"),
            ..Default::default()
        };
        let text = review_text(&review, "install");
        assert!(text.contains("Additions\n  None"));
        assert!(text.contains("Replacements\n  None"));
        assert!(text.contains("Removals\n  None"));
        assert!(
            text.contains("Selected packages resolve together with any pending system upgrade.")
        );
    }
}
