//! Managed file-backed `hosts` response policies.
//!
//! Each managed tag owns exactly one writable `.txt` source and one published
//! generation. A replacement compiles a complete candidate, records the
//! accepted lines, persists them with a same-directory temporary file and
//! rename, and only then publishes the new generation. A reader that already
//! took the previous `Rc` finishes on it, and a failed replacement leaves both
//! the file and the live rules unchanged.
//!
//! Like `managed_ip`, a tag is manageable only when it reads one dedicated
//! `.txt` file and no inline entries: an inline or shared source would be
//! rewritten by the next YAML save or by another reader.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::managed::{PersistFault, persist_rules_atomically};
use crate::policy::{DomainPayload, HostAddresses, Live, POLICY_RULE_LIMIT, compile_hosts_lines};

/// Largest hosts source the WebUI may replace. The API reads a replacement in
/// one request body, so a larger file is not offered for editing.
pub(crate) const MANAGED_HOSTS_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum ReplaceError {
    Limits,
    /// A rule the compiler rejected; the message names the line.
    Invalid(String),
    Failed(String),
}

pub(crate) struct ManagedHosts {
    /// The writable source, or `None` when the tag declares no file at all.
    pub(crate) file: Option<PathBuf>,
    /// Why this tag cannot be edited, or `None` when it can.
    pub(crate) reason: Option<String>,
    rules: Rc<Live<DomainPayload<HostAddresses>>>,
    fault: Cell<PersistFault>,
    /// The rule-source write lock of the source, shared with every owner of the
    /// same file. `None` when the tag has no writable file at all.
    update: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl ManagedHosts {
    /// Why this tag cannot be edited, or `None` when it can. This is the single
    /// judgment behind both the management record and line recording.
    fn ineligibility(inline: &[String], files: &[PathBuf]) -> Option<String> {
        if !inline.is_empty() {
            return Some("inline entries are configured".into());
        }
        if files.len() != 1 {
            return Some(format!(
                "requires one .txt file; {} files configured",
                files.len()
            ));
        }
        if !files[0]
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
        {
            return Some("the file is not a .txt source".into());
        }
        match std::fs::metadata(&files[0]) {
            Ok(metadata) if metadata.len() > MANAGED_HOSTS_MAX_BYTES as u64 => Some(format!(
                "the file is larger than the {MANAGED_HOSTS_MAX_BYTES}-byte editable limit"
            )),
            Ok(_) => None,
            Err(error) => Some(format!("cannot read the source file: {error}")),
        }
    }

    /// True when this tag may be edited, so its compiled payload records the
    /// source lines for `/show`. Checked before compiling so a large or
    /// inline-only hosts policy pays nothing.
    pub(crate) fn records_lines(inline: &[String], files: &[PathBuf]) -> bool {
        Self::ineligibility(inline, files).is_none()
    }

    pub(crate) fn new(
        inline: &[String],
        files: &[PathBuf],
        rules: Rc<Live<DomainPayload<HostAddresses>>>,
    ) -> Self {
        let reason = Self::ineligibility(inline, files);
        // Write the actual source, preserving a declared symlink to it.
        let file = files
            .first()
            .map(|file| crate::managed_ip::actual_path(file));
        let update = file
            .as_ref()
            .map(|file| crate::rule_sources::write_lock(file.clone()));
        Self {
            file,
            reason,
            rules,
            fault: Cell::new(PersistFault::None),
            update,
        }
    }

    /// The accepted lines of the current generation.
    pub(crate) fn show(&self) -> String {
        let payload = self.rules.get();
        let mut body = String::new();
        for line in payload.lines() {
            body.push_str(line);
            body.push('\n');
        }
        body
    }

    pub(crate) fn rule_count(&self) -> usize {
        self.rules.get().len()
    }

    /// Compiles, persists and then publishes one complete candidate. An error
    /// leaves the file, the generation and the live rules unchanged.
    pub(crate) async fn replace(&self, values: Vec<String>) -> Result<usize, ReplaceError> {
        let _lock = match &self.update {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let file = self
            .file
            .clone()
            .ok_or_else(|| ReplaceError::Failed("no writable file".into()))?;
        if values.len() > POLICY_RULE_LIMIT
            || values.iter().map(|value| value.len() + 1).sum::<usize>() > MANAGED_HOSTS_MAX_BYTES
        {
            return Err(ReplaceError::Limits);
        }
        let fault = self.fault.get();
        let compiled = crate::rule_sources::on_build_thread(move || {
            let compiled = compile_hosts_lines(&values, "post")
                .map_err(|error| ReplaceError::Invalid(error.to_string()))?;
            persist_rules_atomically(&file, compiled.lines(), fault)
                .map_err(|error| ReplaceError::Failed(error.to_string()))?;
            Ok::<_, ReplaceError>(compiled)
        })
        .await
        .map_err(ReplaceError::Failed)??;
        let payload = compiled.into_payload();
        let count = payload.len();
        self.rules.replace(Rc::new(payload));
        Ok(count)
    }

    #[cfg(test)]
    pub(crate) fn inject_fault(&self, fault: PersistFault) {
        self.fault.set(fault);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::compile_hosts_lines;

    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("managed-hosts-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn fixture(
        name: &str,
        initial: &[&str],
    ) -> (
        Rc<Live<DomainPayload<HostAddresses>>>,
        ManagedHosts,
        PathBuf,
    ) {
        let dir = scratch(name);
        let file = dir.join("hosts.txt");
        std::fs::write(&file, format!("{}\n", initial.join("\n"))).unwrap();
        let values: Vec<String> = initial.iter().map(|line| (*line).to_owned()).collect();
        let payload = compile_hosts_lines(&values, "seed").unwrap().into_payload();
        let rules = Rc::new(Live::new(payload));
        let managed = ManagedHosts::new(&[], std::slice::from_ref(&file), Rc::clone(&rules));
        (rules, managed, file)
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn replacement_publishes_the_new_generation_and_writes_the_source() {
        let (rules, set, file) = fixture("replace", &["a.example 192.0.2.1"]);
        assert!(set.reason.is_none());
        let count = block_on(set.replace(vec![
            "b.example 198.51.100.2".into(),
            "# keep me".into(),
            "a.example 198.51.100.3".into(),
        ]))
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            set.show(),
            "b.example 198.51.100.2\n# keep me\na.example 198.51.100.3\n"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), set.show());
        let payload = rules.get();
        assert!(payload.lookup("b.example").is_some());
        assert_eq!(
            payload.lookup("a.example").unwrap().ipv4[0].to_string(),
            "198.51.100.3"
        );
    }

    #[test]
    fn a_failed_write_keeps_the_file_and_the_live_rules() {
        let (rules, set, file) = fixture("fail", &["keep.example 203.0.113.1"]);
        set.inject_fault(PersistFault::Rename);
        let error = block_on(set.replace(vec!["new.example 203.0.113.9".into()])).unwrap_err();
        assert!(matches!(error, ReplaceError::Failed(_)));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "keep.example 203.0.113.1\n"
        );
        assert!(rules.get().lookup("keep.example").is_some());
        assert!(rules.get().lookup("new.example").is_none());
    }

    #[test]
    fn a_rejected_line_names_the_submitted_line_and_changes_nothing() {
        let (rules, set, file) = fixture("invalid", &["keep.example 203.0.113.1"]);
        let error = block_on(set.replace(vec![
            "ok.example 198.51.100.1".into(),
            "bad.example 999.1.1.1".into(),
        ]))
        .unwrap_err();
        let ReplaceError::Invalid(message) = error else {
            panic!("a rejected rule is an invalid submission")
        };
        assert!(message.contains("post[2]"), "{message}");
        assert!(message.contains("999.1.1.1"), "{message}");
        assert!(rules.get().lookup("ok.example").is_none());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "keep.example 203.0.113.1\n"
        );
    }

    #[test]
    fn an_oversized_submission_is_rejected_before_anything_is_written() {
        let (rules, set, file) = fixture("limits", &["a.example 192.0.2.1"]);
        let oversized = "x".repeat(MANAGED_HOSTS_MAX_BYTES);
        let error = block_on(set.replace(vec![oversized])).unwrap_err();
        assert!(matches!(error, ReplaceError::Limits));
        assert!(rules.get().lookup("a.example").is_some());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "a.example 192.0.2.1\n"
        );
    }

    #[test]
    fn only_a_dedicated_single_txt_source_is_manageable() {
        let dir = scratch("reasons");
        let file = dir.join("hosts.txt");
        std::fs::write(&file, "a.example 192.0.2.1\n").unwrap();
        let payload = compile_hosts_lines(&["a.example 192.0.2.1".into()], "seed")
            .unwrap()
            .into_payload();
        let rules = Rc::new(Live::new(payload));
        let inline = ManagedHosts::new(
            &["a.example 192.0.2.1".into()],
            std::slice::from_ref(&file),
            Rc::clone(&rules),
        );
        assert!(inline.reason.unwrap().contains("inline"));
        let two = ManagedHosts::new(
            &[],
            &[file.clone(), dir.join("second.txt")],
            Rc::clone(&rules),
        );
        assert!(two.reason.unwrap().contains("requires one .txt file"));
        let other = dir.join("hosts.conf");
        std::fs::write(&other, "a.example 192.0.2.1\n").unwrap();
        let wrong = ManagedHosts::new(&[], std::slice::from_ref(&other), Rc::clone(&rules));
        assert!(wrong.reason.unwrap().contains("not a .txt source"));
        let big = dir.join("big.txt");
        std::fs::write(&big, vec![b'a'; MANAGED_HOSTS_MAX_BYTES + 1]).unwrap();
        let oversized = ManagedHosts::new(&[], std::slice::from_ref(&big), rules);
        assert!(oversized.reason.unwrap().contains("editable limit"));
    }
}
