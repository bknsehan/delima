//! `org.freedesktop.FileManager1`: the interface other applications call to
//! reveal a file in the file manager.
//!
//! The protocol rules are pure ([`parse_show_request`]); the exported object is a
//! thin adapter over them, so what is tested is what ships.

use std::path::PathBuf;

use gtk::{gio, glib};

use crate::ops::uri_to_path;

/// A parsed `ShowFolders` / `ShowItems` request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShowRequest {
    /// Local paths from the URI list, in the order the caller sent them.
    pub paths: Vec<PathBuf>,
    /// URIs that were not local `file://` URIs and were therefore dropped.
    pub rejected: Vec<String>,
}

impl ShowRequest {
    /// The first path, which is the one the window reveals.
    pub fn primary(&self) -> Option<&PathBuf> {
        self.paths.first()
    }

    /// Whether the request names anything revealable.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Parses a `ShowItems`/`ShowFolders` URI list.
///
/// Non-local URIs (`smb://`, `trash://`, remote `file://host/…`) are recorded as
/// rejected rather than silently dropped, so the caller can log why nothing
/// happened.
pub fn parse_show_request(uris: &[String]) -> ShowRequest {
    let mut request = ShowRequest::default();
    for uri in uris {
        match uri_to_path(uri) {
            Some(path) => request.paths.push(path),
            None => request.rejected.push(uri.clone()),
        }
    }
    request
}

/// The XML describing the exported interface.
pub const FILE_MANAGER1_XML: &str = r#"
<node>
  <interface name="org.freedesktop.FileManager1">
    <method name="ShowFolders">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
    <method name="ShowItems">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
    <method name="ShowItemProperties">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
  </interface>
</node>
"#;

/// What the exported object reports back to the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Reveal these items (select the first).
    ShowItems(ShowRequest),
    /// Open these folders.
    ShowFolders(ShowRequest),
    /// Open Properties for the first item.
    ShowItemProperties(ShowRequest),
}

impl Request {
    /// Builds a request from a method name and its URI argument.
    pub fn from_call(method: &str, uris: Vec<String>) -> Option<Self> {
        let request = parse_show_request(&uris);
        match method {
            "ShowItems" => Some(Request::ShowItems(request)),
            "ShowFolders" => Some(Request::ShowFolders(request)),
            "ShowItemProperties" => Some(Request::ShowItemProperties(request)),
            _ => None,
        }
    }

    /// The parsed URI list shared by every FileManager1 method.
    pub fn show_request(&self) -> &ShowRequest {
        match self {
            Request::ShowItems(request)
            | Request::ShowFolders(request)
            | Request::ShowItemProperties(request) => request,
        }
    }

    /// The path this request targets, if any.
    pub fn target(&self) -> Option<&PathBuf> {
        self.show_request().primary()
    }

    /// Whether the request should select the target rather than just open it.
    pub fn selects(&self) -> bool {
        matches!(self, Request::ShowItems(_))
    }
}

/// One window operation produced by a FileManager1 call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAction {
    /// Reveal one target with `FilesWindow::reveal_path`: select it and scroll.
    Reveal(PathBuf),
    /// Reveal a folder with `FilesWindow::reveal_path`, which routes through
    /// `tabs::plan_select` (reuse an open tab or open a new one).
    RevealFolder(PathBuf),
    /// Open Properties for the path; the caller presents the window.
    Properties(PathBuf),
}

/// What the window must do for one FileManager1 call.
///
/// Pure so method dispatch, multi-URI ordering and URI rejection are tested
/// without a window or a bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchPlan {
    /// Window calls in execution order.
    pub actions: Vec<WindowAction>,
    /// Present the window after running the actions.
    pub present: bool,
}

impl DispatchPlan {
    /// Turns a parsed request into window calls.
    ///
    /// Rejects any non-local URI and an empty request with a `gio::Error` so a
    /// caller never receives success for a request that did nothing.
    pub fn from_request(request: &Request) -> Result<Self, glib::Error> {
        let show = request.show_request();
        if !show.rejected.is_empty() {
            return Err(glib::Error::new(
                gio::IOErrorEnum::InvalidArgument,
                &format!(
                    "FileManager1 request contains unsupported or non-local URIs: {}",
                    show.rejected.join(", ")
                ),
            ));
        }
        if show.paths.is_empty() {
            return Err(glib::Error::new(
                gio::IOErrorEnum::InvalidArgument,
                "FileManager1 request contains no local file URIs",
            ));
        }
        let primary = show.paths[0].clone();
        let extras = show.paths[1..].to_vec();
        let actions = match request {
            Request::ShowItems(_) => {
                // The window exposes a single selection. Open every remaining
                // target as well (its folder lands in a tab via plan_select),
                // then reveal the primary last so it ends selected and scrolled.
                let mut actions: Vec<WindowAction> =
                    extras.into_iter().map(WindowAction::Reveal).collect();
                actions.push(WindowAction::Reveal(primary));
                actions
            }
            Request::ShowFolders(_) => {
                // Never blindly navigate the active tab: reveal_path consults
                // tabs::plan_select so an existing tab is reused or a new one
                // is opened. Keep the first folder focused last.
                let mut actions: Vec<WindowAction> = extras
                    .into_iter()
                    .map(WindowAction::RevealFolder)
                    .collect();
                actions.push(WindowAction::RevealFolder(primary));
                actions
            }
            Request::ShowItemProperties(_) => vec![WindowAction::Properties(primary)],
        };
        Ok(Self {
            actions,
            present: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_items_parses_local_uris() {
        let request = parse_show_request(&[
            "file:///tmp/a.txt".to_string(),
            "file:///tmp/b.txt".to_string(),
        ]);
        assert_eq!(
            request.paths,
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")]
        );
        assert!(request.rejected.is_empty());
        assert_eq!(request.primary(), Some(&PathBuf::from("/tmp/a.txt")));
    }

    #[test]
    fn non_local_uris_are_reported_not_dropped() {
        let request = parse_show_request(&[
            "smb://server/share/file".to_string(),
            "file://remote/tmp/a".to_string(),
            "file:///tmp/ok".to_string(),
        ]);
        assert_eq!(request.paths, vec![PathBuf::from("/tmp/ok")]);
        assert_eq!(
            request.rejected,
            vec!["smb://server/share/file", "file://remote/tmp/a"]
        );
    }

    #[test]
    fn percent_escapes_are_decoded() {
        let request = parse_show_request(&["file:///tmp/with%20space/a.txt".to_string()]);
        assert_eq!(request.paths, vec![PathBuf::from("/tmp/with space/a.txt")]);
    }

    #[test]
    fn an_empty_list_is_empty() {
        let request = parse_show_request(&[]);
        assert!(request.is_empty());
        assert_eq!(request.primary(), None);
    }

    #[test]
    fn method_names_map_to_requests() {
        let uris = vec!["file:///tmp/a".to_string()];
        assert!(matches!(
            Request::from_call("ShowItems", uris.clone()),
            Some(Request::ShowItems(_))
        ));
        assert!(matches!(
            Request::from_call("ShowFolders", uris.clone()),
            Some(Request::ShowFolders(_))
        ));
        assert!(matches!(
            Request::from_call("ShowItemProperties", uris),
            Some(Request::ShowItemProperties(_))
        ));
        assert_eq!(Request::from_call("Nope", vec![]), None);
    }

    #[test]
    fn only_show_items_selects() {
        let uris = vec!["file:///tmp/a".to_string()];
        assert!(
            Request::from_call("ShowItems", uris.clone())
                .unwrap()
                .selects()
        );
        assert!(!Request::from_call("ShowFolders", uris).unwrap().selects());
    }

    #[test]
    fn the_exported_xml_declares_all_methods() {
        for method in ["ShowFolders", "ShowItems", "ShowItemProperties"] {
            assert!(FILE_MANAGER1_XML.contains(method), "{method}");
        }
        assert!(FILE_MANAGER1_XML.contains("org.freedesktop.FileManager1"));
    }

    fn request(method: &str, uris: &[&str]) -> Request {
        Request::from_call(method, uris.iter().map(|uri| (*uri).to_string()).collect())
            .expect("known method")
    }

    #[test]
    fn show_items_plans_every_uri_with_the_primary_last() {
        let plan = DispatchPlan::from_request(&request(
            "ShowItems",
            &[
                "file:///tmp/a.txt",
                "file:///tmp/b.txt",
                "file:///tmp/dir/c.txt",
            ],
        ))
        .unwrap();
        assert!(plan.present);
        assert_eq!(
            plan.actions,
            vec![
                WindowAction::Reveal(PathBuf::from("/tmp/b.txt")),
                WindowAction::Reveal(PathBuf::from("/tmp/dir/c.txt")),
                WindowAction::Reveal(PathBuf::from("/tmp/a.txt")),
            ]
        );
    }

    #[test]
    fn show_folders_uses_the_directory_reveal_plan() {
        let plan = DispatchPlan::from_request(&request(
            "ShowFolders",
            &["file:///tmp/project", "file:///tmp/other"],
        ))
        .unwrap();
        assert_eq!(
            plan.actions,
            vec![
                WindowAction::RevealFolder(PathBuf::from("/tmp/other")),
                WindowAction::RevealFolder(PathBuf::from("/tmp/project")),
            ]
        );
    }

    #[test]
    fn show_item_properties_opens_properties_for_the_primary() {
        let plan = DispatchPlan::from_request(&request(
            "ShowItemProperties",
            &["file:///tmp/report.pdf", "file:///tmp/other.pdf"],
        ))
        .unwrap();
        assert!(plan.present);
        assert_eq!(
            plan.actions,
            vec![WindowAction::Properties(PathBuf::from("/tmp/report.pdf"))]
        );
    }

    #[test]
    fn file_and_directory_targets_choose_their_distinct_plans() {
        let file = DispatchPlan::from_request(&request("ShowItems", &["file:///tmp/a.txt"]))
            .unwrap();
        assert_eq!(
            file.actions,
            vec![WindowAction::Reveal(PathBuf::from("/tmp/a.txt"))]
        );

        let folder = DispatchPlan::from_request(&request("ShowFolders", &["file:///tmp/dir"]))
            .unwrap();
        assert_eq!(
            folder.actions,
            vec![WindowAction::RevealFolder(PathBuf::from("/tmp/dir"))]
        );
    }

    #[test]
    fn non_local_and_empty_requests_are_errors() {
        let non_local = DispatchPlan::from_request(&request("ShowItems", &["smb://server/a"]))
            .expect_err("non-local URI must fail");
        assert!(non_local.matches(gio::IOErrorEnum::InvalidArgument));
        assert!(non_local.message().contains("smb://server/a"));

        let mixed = DispatchPlan::from_request(&request(
            "ShowFolders",
            &["file:///tmp/ok", "trash:///a"],
        ))
        .expect_err("any non-local URI must be reported");
        assert!(mixed.matches(gio::IOErrorEnum::InvalidArgument));
        assert!(mixed.message().contains("trash:///a"));

        let empty = DispatchPlan::from_request(&request("ShowItems", &[]))
            .expect_err("empty request did nothing and must not succeed");
        assert!(empty.matches(gio::IOErrorEnum::InvalidArgument));
    }
}
