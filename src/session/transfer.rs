//! The transfer screen's batch: one source's analysis onto chosen destinations.

use crate::analysis::{self, Plan};

use super::Session;
use super::confirm::{Batch, ConfirmKind};

pub struct PendingBatch {
    pub plans: Vec<Plan>,
    pub failures: Vec<(String, String)>, // dst_id, error
}

impl Session {
    /// Plan copying `src_id` onto every destination, and ask.
    pub fn build_pending(&mut self, src_id: &str, mut dst_ids: Vec<String>) {
        if dst_ids.is_empty() {
            self.status.err("no destinations selected");
            return;
        }
        dst_ids.sort();

        let mut plans = Vec::new();
        let mut failures = Vec::new();
        for dst_id in dst_ids {
            match analysis::build_plan(&self.db, src_id, &dst_id, &self.copy_opts) {
                Ok(plan) => plans.push(plan),
                Err(e) => failures.push((dst_id, e.to_string())),
            }
        }

        self.confirmations
            .open(Batch::Transfer(PendingBatch { plans, failures }));
    }

    /// Write the batch the user was shown. True when the writes were attempted,
    /// so the frontend knows to clear its destination selection.
    pub fn apply_pending(&mut self) -> bool {
        let Some(Batch::Transfer(batch)) = self.confirmations.take(ConfirmKind::Transfer) else {
            return false;
        };

        if !self.preflight() {
            // Put the batch back so the user can read the confirmation again.
            self.confirmations.open(Batch::Transfer(batch));
            return false;
        }

        let backup_path = match self.ensure_session_backup() {
            Ok(p) => p,
            Err(e) => {
                self.confirmations.open(Batch::Transfer(batch));
                self.status.err(format!("master.db backup failed: {e}"));
                return false;
            }
        };

        let total = batch.plans.len();
        let mut errs: Vec<String> = Vec::new();
        for plan in &batch.plans {
            if let Err(e) = analysis::apply_plan_with_backup(&mut self.db, plan, false) {
                let dst_label = plan
                    .dst
                    .title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&plan.dst.id);
                errs.push(format!("\"{dst_label}\": {e}"));
            }
        }
        let ok = total - errs.len();

        if let Err(e) = self.reload_rows() {
            self.status.warn(format!("reload after apply failed: {e}"));
        }

        if errs.is_empty() {
            self.status.ok(format!("Applied {ok}/{total}."));
        } else {
            self.unresolved_errors = true;
            let extra = if errs.len() > 1 {
                format!(" (+{} more)", errs.len() - 1)
            } else {
                String::new()
            };
            self.status.err(format!(
                "Applied {ok}/{total}. Failed → {first}{extra} (backup: {})",
                backup_path.display(),
                first = errs[0],
            ));
        }
        true
    }
}
