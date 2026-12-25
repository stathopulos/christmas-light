//! Structured JSON & Markdown test report model and formatters.

use std::fs;
use std::path::Path;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Outcome of one individual test check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestCaseResult {
    pub id: String,
    pub name: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<serde_json::Value>,
}

/// Complete test suite report serializable to JSON or Markdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestReport {
    pub suite: String,
    pub target: String,
    /// Build ID of the firmware that was tested, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// True only when every identity check in the suite succeeded against the expected build.
    #[serde(skip)]
    pub identity_verified: bool,
    pub timestamp_utc: String,
    pub passed: bool,
    pub total_cases: usize,
    pub passed_cases: usize,
    pub failed_cases: usize,
    pub cases: Vec<TestCaseResult>,
}

impl TestReport {
    pub fn from_cases(
        suite: impl Into<String>,
        target: impl Into<String>,
        cases: Vec<TestCaseResult>,
    ) -> Self {
        let total_cases = cases.len();
        let passed_cases = cases.iter().filter(|c| c.passed).count();
        let failed_cases = total_cases - passed_cases;
        Self {
            suite: suite.into(),
            target: target.into(),
            build_id: None,
            identity_verified: false,
            timestamp_utc: Timestamp::now().to_string(),
            passed: failed_cases == 0,
            total_cases,
            passed_cases,
            failed_cases,
            cases,
        }
    }

    pub fn with_build_id(self, build_id: Option<String>) -> Self {
        Self { build_id, ..self }
    }

    pub fn with_identity_verified(self, identity_verified: bool) -> Self {
        Self {
            identity_verified,
            ..self
        }
    }

    pub fn print_table(&self) {
        println!();
        println!(
            "=== Test Report: {} ({}) [{}] ===",
            self.suite,
            self.target,
            if self.passed { "PASS" } else { "FAIL" }
        );
        if let Some(id) = &self.build_id {
            println!("Firmware build ID: {id}");
        }
        println!("{:<10} {:<6} {:<36} DETAIL", "ID", "STATUS", "TEST");
        println!("{}", "-".repeat(92));
        for c in &self.cases {
            let status = if c.passed { "PASS" } else { "FAIL" };
            println!("{:<10} {:<6} {:<36} {}", c.id, status, c.name, c.detail);
        }
        println!("{}", "-".repeat(92));
        println!(
            "Summary: {}/{} passed ({} failed)",
            self.passed_cases, self.total_cases, self.failed_cases
        );
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!(
            "# Test Report: {} ({})\n\n",
            self.suite, self.target
        ));
        md.push_str(&format!(
            "- **Result:** {}\n- **Timestamp (UTC):** `{}`\n- **Passed:** {}/{}\n\n",
            if self.passed { "PASS" } else { "FAIL" },
            self.timestamp_utc,
            self.passed_cases,
            self.total_cases
        ));
        if let Some(id) = &self.build_id {
            md.insert_str(md.len() - 1, &format!("- **Firmware build ID:** `{id}`\n"));
        }
        md.push_str("| ID | Status | Test | Duration (ms) | Detail |\n");
        md.push_str("| --- | :---: | --- | ---: | --- |\n");
        for c in &self.cases {
            md.push_str(&format!(
                "| `{}` | {} | {} | {} | {} |\n",
                c.id,
                if c.passed { "PASS" } else { "FAIL" },
                c.name,
                c.duration_ms,
                c.detail.replace('|', "\\|")
            ));
        }
        md
    }

    pub fn write_outputs(
        &self,
        json_path: Option<&Path>,
        md_path: Option<&Path>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(p) = json_path {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(p, serde_json::to_string_pretty(self)?)?;
            println!("Wrote JSON report: {}", p.display());
        }
        if let Some(p) = md_path {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(p, self.to_markdown())?;
            println!("Wrote Markdown report: {}", p.display());
        }
        Ok(())
    }
}
