//! Configuration for the audit log (`src/service/audit_log`): who did what.
//! Not to be confused with `[maintenance.audit]`, which replaces zmaudit.pl.

use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AuditLogConfig {
    /// Write entries. When false nothing is recorded; entries already written
    /// can still be read.
    pub enabled: bool,

    /// Also record who watched live or recorded video. Off by default, because
    /// it writes a lot. Downloads and exports are recorded either way.
    pub record_viewing: bool,

    /// Remove entries older than this many days. `0` keeps them for ever.
    pub retention_days: u32,
}

impl Default for AuditLogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            record_viewing: false,
            retention_days: 365,
        }
    }
}
