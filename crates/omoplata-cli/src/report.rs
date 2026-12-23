//! Machine-readable (`--json`) output for the commands automation builds on
//! (#35, ADR-0011).
//!
//! Every report is a single JSON object on stdout, so a script reads carrying
//! counts as data instead of scraping human-oriented stderr. Field names are
//! part of the CLI's interface: add fields freely, never rename or remove one.

use serde::Serialize;

use crate::{LandReport, Reconciliation};

/// Print `value` as one line of JSON on stdout.
pub(crate) fn print_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

/// The state of a `reconciled/<queue>` head after a landing or reconcile.
#[derive(Debug, Serialize)]
pub(crate) struct ReconciledJson {
    /// The ref name, e.g. `reconciled/trunk`.
    #[serde(rename = "ref")]
    pub(crate) ref_name: String,
    /// The reconciled tree's object id.
    pub(crate) tip: String,
    /// Files in the reconciled tree.
    pub(crate) files: usize,
    /// Files whose merge was clean.
    pub(crate) clean_files: usize,
    /// Files whose merge produced conflict values.
    pub(crate) conflicted_files: Vec<String>,
    /// Files the landing deleted from the queue's head.
    pub(crate) deleted_files: Vec<String>,
    /// Total conflict values the reconciled head carries.
    pub(crate) carried: usize,
}

impl ReconciledJson {
    pub(crate) fn new(queue: &str, rec: &Reconciliation) -> Self {
        Self {
            ref_name: format!("reconciled/{queue}"),
            tip: rec.tip.to_string(),
            files: rec.files,
            clean_files: rec.files - rec.conflicted.len(),
            conflicted_files: rec.conflicted.clone(),
            deleted_files: rec.deleted.clone(),
            carried: rec.carried,
        }
    }
}

/// One landed submission.
#[derive(Debug, Serialize)]
pub(crate) struct LandedJson {
    pub(crate) submission: String,
    pub(crate) message: String,
}

/// One advisory backport offer.
#[derive(Debug, Serialize)]
pub(crate) struct BackportJson {
    pub(crate) submission: String,
    pub(crate) queue: String,
}

/// `omo land --json`.
#[derive(Debug, Serialize)]
pub(crate) struct LandJson {
    pub(crate) queue: String,
    pub(crate) landed: Vec<LandedJson>,
    pub(crate) reconciled: ReconciledJson,
    /// `"passed"` / `"failed"` when the queue validates, else `null`.
    pub(crate) validation: Option<&'static str>,
    pub(crate) backports: Vec<BackportJson>,
}

impl From<&LandReport> for LandJson {
    fn from(r: &LandReport) -> Self {
        Self {
            queue: r.queue.clone(),
            landed: r
                .landed
                .iter()
                .map(|(submission, message)| LandedJson {
                    submission: submission.clone(),
                    message: message.clone(),
                })
                .collect(),
            reconciled: ReconciledJson::new(&r.queue, &r.rec),
            validation: r.validated.map(|ok| if ok { "passed" } else { "failed" }),
            backports: r
                .backports
                .iter()
                .map(|(submission, queue)| BackportJson {
                    submission: submission.clone(),
                    queue: queue.clone(),
                })
                .collect(),
        }
    }
}

/// `omo reconcile --json`.
#[derive(Debug, Serialize)]
pub(crate) struct ReconcileJson<'a> {
    pub(crate) queue: &'a str,
    pub(crate) submissions: Vec<String>,
    pub(crate) reconciled: ReconciledJson,
}

/// One carried conflict value, as listed by `omo conflicts --json` and
/// `omo resolve list --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ValueJson {
    /// The queue whose reconciled head carries it (`null` for a working file).
    pub(crate) queue: Option<String>,
    /// The file carrying it (tree-relative in repository mode).
    pub(crate) path: String,
    /// 0-based index of the value within its file: the `--index` to pass to
    /// `omo resolve show/apply`.
    pub(crate) index: usize,
    /// The containing definition, when known.
    pub(crate) definition: Option<String>,
    /// 1-based line of the `<<<<<<<` marker.
    pub(crate) line: usize,
    /// 1-based line of the `>>>>>>>` marker.
    pub(crate) end_line: usize,
    /// Lines on the onto (left, landed mainline) side.
    pub(crate) onto_lines: usize,
    /// Lines on the mine (right, incoming change) side.
    pub(crate) mine_lines: usize,
}

/// A file whose marker structure could not be parsed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MalformedJson {
    pub(crate) queue: Option<String>,
    pub(crate) path: String,
}

/// `omo conflicts --json` / `omo resolve list --json`.
#[derive(Debug, Serialize)]
pub(crate) struct ValuesJson {
    pub(crate) count: usize,
    pub(crate) values: Vec<ValueJson>,
    /// Files skipped because their markers are malformed.
    pub(crate) malformed: Vec<MalformedJson>,
}
