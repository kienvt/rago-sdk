use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use rago_core::RagoError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DepartmentQuota {
    pub tenant_id: String,
    pub department_id: String,
    pub max_tokens: u64,
    pub max_cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargebackEntry {
    pub tenant_id: String,
    pub department_id: String,
    pub tokens_used: u64,
    pub cost_usd_used: f64,
    pub requests_count: u64,
    pub max_tokens: u64,
    pub max_cost_usd: f64,
}

#[derive(Debug, Clone)]
struct LedgerBucket {
    quota: DepartmentQuota,
    tokens_used: u64,
    cost_usd_used: f64,
    requests_count: u64,
}

/// Per-department token & cost quota enforcer and chargeback ledger.
#[derive(Debug, Clone, Default)]
pub struct DepartmentQuotaLedger {
    buckets: Arc<RwLock<BTreeMap<(String, String), LedgerBucket>>>,
}

impl DepartmentQuotaLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_quota(&self, quota: DepartmentQuota) -> Result<(), RagoError> {
        let mut guard = self
            .buckets
            .write()
            .map_err(|_| RagoError::Internal("quota ledger lock poisoned".to_string()))?;
        let key = (quota.tenant_id.clone(), quota.department_id.clone());
        guard
            .entry(key)
            .and_modify(|b| b.quota = quota.clone())
            .or_insert(LedgerBucket {
                quota,
                tokens_used: 0,
                cost_usd_used: 0.0,
                requests_count: 0,
            });
        Ok(())
    }

    /// Atomically checks and records usage for `(tenant_id, department_id)`.
    /// Returns `RagoError::BudgetExceeded` if the quota would be breached.
    pub fn record_usage(
        &self,
        tenant_id: &str,
        department_id: &str,
        tokens: u64,
        cost_usd: f64,
    ) -> Result<ChargebackEntry, RagoError> {
        let mut guard = self
            .buckets
            .write()
            .map_err(|_| RagoError::Internal("quota ledger lock poisoned".to_string()))?;
        let key = (tenant_id.to_string(), department_id.to_string());
        let Some(bucket) = guard.get_mut(&key) else {
            return Ok(ChargebackEntry {
                tenant_id: tenant_id.to_string(),
                department_id: department_id.to_string(),
                tokens_used: tokens,
                cost_usd_used: cost_usd,
                requests_count: 1,
                max_tokens: 0,
                max_cost_usd: 0.0,
            });
        };

        let next_tokens = bucket.tokens_used.saturating_add(tokens);
        let next_cost = bucket.cost_usd_used + cost_usd.max(0.0);

        if bucket.quota.max_tokens > 0 && next_tokens > bucket.quota.max_tokens {
            return Err(RagoError::BudgetExceeded(format!(
                "department '{department_id}' exceeded token quota ({next_tokens} > {})",
                bucket.quota.max_tokens
            )));
        }
        if bucket.quota.max_cost_usd > 0.0 && next_cost > bucket.quota.max_cost_usd {
            return Err(RagoError::BudgetExceeded(format!(
                "department '{department_id}' exceeded USD quota (${next_cost:.4} > ${:.4})",
                bucket.quota.max_cost_usd
            )));
        }

        bucket.tokens_used = next_tokens;
        bucket.cost_usd_used = next_cost;
        bucket.requests_count = bucket.requests_count.saturating_add(1);

        Ok(ChargebackEntry {
            tenant_id: bucket.quota.tenant_id.clone(),
            department_id: bucket.quota.department_id.clone(),
            tokens_used: bucket.tokens_used,
            cost_usd_used: bucket.cost_usd_used,
            requests_count: bucket.requests_count,
            max_tokens: bucket.quota.max_tokens,
            max_cost_usd: bucket.quota.max_cost_usd,
        })
    }

    pub fn chargeback_report(&self, tenant_id: &str) -> Result<Vec<ChargebackEntry>, RagoError> {
        let guard = self
            .buckets
            .read()
            .map_err(|_| RagoError::Internal("quota ledger lock poisoned".to_string()))?;
        Ok(guard
            .values()
            .filter(|b| b.quota.tenant_id == tenant_id)
            .map(|b| ChargebackEntry {
                tenant_id: b.quota.tenant_id.clone(),
                department_id: b.quota.department_id.clone(),
                tokens_used: b.tokens_used,
                cost_usd_used: b.cost_usd_used,
                requests_count: b.requests_count,
                max_tokens: b.quota.max_tokens,
                max_cost_usd: b.quota.max_cost_usd,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_ledger_enforces_hard_limit_and_reports_chargeback() {
        let ledger = DepartmentQuotaLedger::new();
        ledger
            .set_quota(DepartmentQuota {
                tenant_id: "t1".to_string(),
                department_id: "finance".to_string(),
                max_tokens: 1_000,
                max_cost_usd: 1.0,
            })
            .unwrap();

        let e1 = ledger.record_usage("t1", "finance", 600, 0.40).unwrap();
        assert_eq!(e1.tokens_used, 600);
        assert_eq!(e1.requests_count, 1);

        // Exceeds 1000 tokens -> rejected cleanly without mutating state!
        let err = ledger.record_usage("t1", "finance", 500, 0.20).unwrap_err();
        assert!(matches!(err, RagoError::BudgetExceeded(_)));

        let report = ledger.chargeback_report("t1").unwrap();
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].tokens_used, 600);
    }
}
