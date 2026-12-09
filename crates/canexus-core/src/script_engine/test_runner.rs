//! Structured, bounded reports for trusted Python function tests.
//! No project code is executed by construction or report serialization.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Maximum number of discovered test functions per file.
pub const MAX_TEST_CASES: usize = 128;
const MAX_DETAIL_BYTES: usize = 512;

/// Host-selected wall-clock deadlines, enforced by the script control worker.
#[derive(Clone, Copy, Debug)]
pub struct TestLimits {
    pub suite_timeout: Duration,
    pub case_timeout: Duration,
}

impl Default for TestLimits {
    fn default() -> Self {
        Self {
            suite_timeout: Duration::from_secs(300),
            case_timeout: Duration::from_secs(30),
        }
    }
}

impl TestLimits {
    pub(crate) fn valid(self) -> bool {
        !self.suite_timeout.is_zero()
            && !self.case_timeout.is_zero()
            && self.case_timeout <= self.suite_timeout
            && self.suite_timeout <= Duration::from_secs(86_400)
    }
}

/// Owner-selected test discovery or execution mode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum TestSelection {
    #[default]
    All,
    Only(Vec<String>),
    Discover,
}

impl TestSelection {
    /// Validates bounded, unique, portable function identities before launch.
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Only(names) => {
                !names.is_empty()
                    && names.len() <= MAX_TEST_CASES
                    && names
                        .iter()
                        .enumerate()
                        .all(|(index, name)| valid_name(name) && !names[..index].contains(name))
            }
            _ => true,
        }
    }

    fn accepts(&self, name: &str) -> bool {
        match self {
            Self::Only(names) => names.iter().any(|selected| selected == name),
            _ => true,
        }
    }
}

fn valid_name(name: &str) -> bool {
    name.starts_with("test_")
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Overall progress of one file's test execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestPhase {
    Discovering,
    Running,
    AwaitingExit,
    Aborting,
    Finished,
    Discovered,
    TimedOut,
    Cancelled,
    WorkerError,
}

/// Stable case outcomes, including cases that never ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Pending,
    Running,
    Passed,
    Failed,
    Skipped,
    Error,
    TimedOut,
    Cancelled,
    NotRun,
}

/// A named top-level test function with a project-relative file identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TestCase {
    pub name: String,
    pub line: u32,
    pub outcome: TestOutcome,
    pub duration_ms: u64,
    pub detail: String,
}

/// A snapshot suitable for the GUI, CLI and machine-readable JSON.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TestReport {
    pub file: String,
    /// Discovery never executes the project file.
    pub discovery_only: bool,
    pub phase: TestPhase,
    pub cases: Vec<TestCase>,
    pub diagnostic: String,
}

impl TestReport {
    /// Deterministic exit status, available only after terminal completion.
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        match self.phase {
            TestPhase::Finished => {
                if self
                    .cases
                    .iter()
                    .any(|case| case.outcome == TestOutcome::Error)
                {
                    Some(2)
                } else if self
                    .cases
                    .iter()
                    .any(|case| case.outcome == TestOutcome::Failed)
                {
                    Some(1)
                } else {
                    Some(0)
                }
            }
            TestPhase::Discovered => Some(0),
            TestPhase::WorkerError => Some(2),
            TestPhase::TimedOut => Some(3),
            TestPhase::Cancelled => Some(4),
            _ => None,
        }
    }

    /// Machine-readable JSON for the current snapshot.
    pub fn json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    /// JUnit XML for a terminal report. Logs remain in the bounded worker streams.
    #[must_use]
    pub fn junit_xml(&self) -> Option<String> {
        if self.discovery_only {
            return None;
        }
        self.exit_code()?;
        let failures = self
            .cases
            .iter()
            .filter(|case| case.outcome == TestOutcome::Failed)
            .count();
        let suite_error = matches!(self.phase, TestPhase::WorkerError | TestPhase::TimedOut);
        let suite_cancelled = self.phase == TestPhase::Cancelled;
        let errors = self
            .cases
            .iter()
            .filter(|case| matches!(case.outcome, TestOutcome::Error | TestOutcome::TimedOut))
            .count()
            + usize::from(suite_error);
        let skipped = self
            .cases
            .iter()
            .filter(|case| {
                matches!(
                    case.outcome,
                    TestOutcome::Skipped | TestOutcome::Cancelled | TestOutcome::NotRun
                )
            })
            .count()
            + usize::from(suite_cancelled);
        let mut xml = String::new();
        let file = xml_escape(&self.file);
        let tests = self.cases.len() + usize::from(suite_error || suite_cancelled);
        let _ = writeln!(
            xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"{file}\" tests=\"{tests}\" failures=\"{failures}\" errors=\"{errors}\" skipped=\"{skipped}\">"
        );
        for case in &self.cases {
            let name = xml_escape(&case.name);
            let seconds = case.duration_ms / 1000;
            let millis = case.duration_ms % 1000;
            let detail = xml_escape(&case.detail);
            let _ = write!(
                xml,
                "  <testcase classname=\"{file}\" name=\"{name}\" time=\"{seconds}.{millis:03}\">"
            );
            match case.outcome {
                TestOutcome::Failed => {
                    let _ = write!(xml, "<failure>{detail}</failure>");
                }
                TestOutcome::Error | TestOutcome::TimedOut => {
                    let _ = write!(xml, "<error>{detail}</error>");
                }
                TestOutcome::Skipped | TestOutcome::Cancelled | TestOutcome::NotRun => {
                    let _ = write!(xml, "<skipped>{detail}</skipped>");
                }
                _ => {}
            }
            xml.push_str("</testcase>\n");
        }
        if suite_error {
            let diagnostic = xml_escape(&self.diagnostic);
            let _ = writeln!(xml, "  <testcase classname=\"{file}\" name=\"__suite__\"><error>{diagnostic}</error></testcase>");
        }
        if suite_cancelled {
            let diagnostic = xml_escape(&self.diagnostic);
            let _ = writeln!(xml, "  <testcase classname=\"{file}\" name=\"__suite__\"><skipped>{diagnostic}</skipped></testcase>");
        }
        xml.push_str("</testsuite>\n");
        Some(xml)
    }
}

fn xml_escape(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(ch),
            ch if ch >= '\u{20}' && ch != '\u{fffe}' && ch != '\u{ffff}' => escaped.push(ch),
            _ => escaped.push('\u{fffd}'),
        }
    }
    escaped
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    name: String,
    line: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultParams {
    name: String,
    outcome: TestOutcome,
    detail: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diagnostic {
    detail: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, &'static str> {
    serde_json::from_value(value).map_err(|_| "invalid_params")
}

pub(crate) struct TestRun {
    report: TestReport,
    limits: TestLimits,
    selection: TestSelection,
    began: Instant,
    active: Option<(usize, Instant)>,
    next: usize,
}

impl TestRun {
    pub(crate) fn new(file: String, limits: TestLimits, selection: TestSelection) -> Self {
        Self {
            report: TestReport {
                file,
                discovery_only: selection == TestSelection::Discover,
                phase: TestPhase::Discovering,
                cases: Vec::new(),
                diagnostic: String::new(),
            },
            limits,
            selection,
            began: Instant::now(),
            active: None,
            next: 0,
        }
    }

    pub(crate) fn snapshot(&self) -> TestReport {
        self.report.clone()
    }

    pub(crate) fn expired(&self) -> bool {
        self.report.phase == TestPhase::TimedOut
            || self.began.elapsed() >= self.limits.suite_timeout
            || self
                .active
                .is_some_and(|(_, began)| began.elapsed() >= self.limits.case_timeout)
    }

    pub(crate) fn request(&mut self, method: &str, value: Value) -> Result<Value, &'static str> {
        if self.expired() {
            self.interrupt(TestPhase::TimedOut, "test deadline exceeded");
            return Err("test_timeout");
        }
        match method {
            "test_plan" if self.report.phase == TestPhase::Discovering => {
                let _: Empty = params(value)?;
                return Ok(json!({
                    "discover": self.report.discovery_only,
                    "cases": match &self.selection {
                        TestSelection::Only(names) => Some(names),
                        _ => None,
                    },
                }));
            }
            "test_register" if self.report.phase == TestPhase::Discovering => {
                let p: Register = params(value)?;
                if self.report.cases.len() >= MAX_TEST_CASES
                    || !valid_name(&p.name)
                    || !self.selection.accepts(&p.name)
                    || p.line == 0
                    || self.report.cases.iter().any(|case| case.name == p.name)
                {
                    return Err("invalid_test_case");
                }
                self.report.cases.push(TestCase {
                    name: p.name,
                    line: p.line,
                    outcome: TestOutcome::Pending,
                    duration_ms: 0,
                    detail: String::new(),
                });
            }
            "test_discovered"
                if self.report.phase == TestPhase::Discovering && self.report.discovery_only =>
            {
                let _: Empty = params(value)?;
                self.report.phase = TestPhase::AwaitingExit;
            }
            "test_ready"
                if self.report.phase == TestPhase::Discovering && !self.report.discovery_only =>
            {
                let _: Empty = params(value)?;
                if self.report.cases.is_empty() {
                    return Err("no_tests");
                }
                if let TestSelection::Only(names) = &self.selection {
                    if self.report.cases.len() != names.len() {
                        return Err("missing_test_case");
                    }
                }
                self.report.phase = TestPhase::Running;
            }
            "test_begin" if self.report.phase == TestPhase::Running && self.active.is_none() => {
                let p: Named = params(value)?;
                let case = self
                    .report
                    .cases
                    .get_mut(self.next)
                    .ok_or("invalid_test_state")?;
                if case.name != p.name {
                    return Err("invalid_test_case");
                }
                case.outcome = TestOutcome::Running;
                self.active = Some((self.next, Instant::now()));
            }
            "test_result" if self.report.phase == TestPhase::Running => {
                let p: ResultParams = params(value)?;
                let (index, began) = self.active.ok_or("invalid_test_state")?;
                let case = &mut self.report.cases[index];
                if case.name != p.name
                    || p.detail.len() > MAX_DETAIL_BYTES
                    || !matches!(
                        p.outcome,
                        TestOutcome::Passed
                            | TestOutcome::Failed
                            | TestOutcome::Skipped
                            | TestOutcome::Error
                    )
                {
                    return Err("invalid_test_case");
                }
                case.outcome = p.outcome;
                case.duration_ms = elapsed_ms(began);
                case.detail = p.detail;
                self.active = None;
                self.next += 1;
            }
            "test_finish" if self.report.phase == TestPhase::Running => {
                let _: Empty = params(value)?;
                if self.active.is_some() || self.next != self.report.cases.len() {
                    return Err("invalid_test_state");
                }
                self.report.phase = TestPhase::AwaitingExit;
            }
            "test_abort"
                if matches!(
                    self.report.phase,
                    TestPhase::Discovering | TestPhase::Running
                ) =>
            {
                let p: Diagnostic = params(value)?;
                if p.detail.len() > MAX_DETAIL_BYTES {
                    return Err("invalid_params");
                }
                self.interrupt(TestPhase::WorkerError, &p.detail);
                self.report.phase = TestPhase::Aborting;
            }
            _ => return Err("invalid_test_state"),
        }
        Ok(json!({}))
    }

    pub(crate) fn process_exit(&mut self, success: bool) {
        if self.report.phase == TestPhase::Aborting {
            self.report.phase = TestPhase::WorkerError;
        } else if self.report.phase == TestPhase::AwaitingExit && success {
            self.report.phase = if self.report.discovery_only {
                TestPhase::Discovered
            } else {
                TestPhase::Finished
            };
        } else if self.report.exit_code().is_none() {
            self.interrupt(
                TestPhase::WorkerError,
                "worker exited without completing the test protocol",
            );
        }
    }

    pub(crate) fn interrupt(&mut self, phase: TestPhase, detail: &str) {
        if self.report.exit_code().is_some() {
            return;
        }
        if let Some((index, began)) = self.active.take() {
            let case = &mut self.report.cases[index];
            case.outcome = match phase {
                TestPhase::TimedOut => TestOutcome::TimedOut,
                TestPhase::Cancelled => TestOutcome::Cancelled,
                _ => TestOutcome::Error,
            };
            case.duration_ms = elapsed_ms(began);
            case.detail = detail.into();
        }
        for case in &mut self.report.cases {
            if case.outcome == TestOutcome::Pending {
                case.outcome = TestOutcome::NotRun;
            }
        }
        self.report.phase = phase;
        self.report.diagnostic = detail.into();
    }
}

fn elapsed_ms(began: Instant) -> u64 {
    u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_state_machine_and_junit() {
        let mut run = TestRun::new(
            "tests/a&b.py".into(),
            TestLimits::default(),
            TestSelection::All,
        );
        assert_eq!(
            run.request("test_finish", json!({})),
            Err("invalid_test_state")
        );
        run.request("test_register", json!({"name":"test_one","line":2}))
            .unwrap();
        assert_eq!(
            run.request("test_register", json!({"name":"test_one","line":3})),
            Err("invalid_test_case")
        );
        run.request("test_ready", json!({})).unwrap();
        run.request("test_begin", json!({"name":"test_one"}))
            .unwrap();
        run.request(
            "test_result",
            json!({"name":"test_one","outcome":"failed","detail":"<bad>&\u{0}"}),
        )
        .unwrap();
        run.request("test_finish", json!({})).unwrap();
        assert_eq!(run.snapshot().exit_code(), None);
        run.process_exit(true);
        let report = run.snapshot();
        assert_eq!(report.exit_code(), Some(1));
        let xml = report.junit_xml().unwrap();
        assert!(xml.contains("tests/a&amp;b.py"));
        assert!(xml.contains("&lt;bad&gt;&amp;\u{fffd}"));
        assert!(xml.contains("failures=\"1\""));
    }

    #[test]
    fn incomplete_worker_never_reports_success() {
        let mut run = TestRun::new("case.py".into(), TestLimits::default(), TestSelection::All);
        run.request("test_register", json!({"name":"test_a","line":1}))
            .unwrap();
        run.request("test_register", json!({"name":"test_b","line":2}))
            .unwrap();
        run.request("test_ready", json!({})).unwrap();
        run.request("test_begin", json!({"name":"test_a"})).unwrap();
        run.process_exit(true);
        let report = run.snapshot();
        assert_eq!(report.exit_code(), Some(2));
        assert_eq!(report.cases[0].outcome, TestOutcome::Error);
        assert_eq!(report.cases[1].outcome, TestOutcome::NotRun);
    }

    #[test]
    fn selection_is_bounded_and_discovery_cannot_run_tests() {
        assert!(!TestSelection::Only(Vec::new()).valid());
        assert!(!TestSelection::Only(vec!["test_a".into(), "test_a".into()]).valid());
        assert!(!TestSelection::Only(vec!["other".into()]).valid());
        let mut run = TestRun::new(
            "tests.py".into(),
            TestLimits::default(),
            TestSelection::Discover,
        );
        run.request("test_register", json!({"name":"test_a","line":1}))
            .unwrap();
        assert_eq!(
            run.request("test_ready", json!({})),
            Err("invalid_test_state")
        );
        run.request("test_discovered", json!({})).unwrap();
        assert_eq!(run.snapshot().exit_code(), None);
        run.process_exit(true);
        assert_eq!(run.snapshot().phase, TestPhase::Discovered);
        assert!(run.snapshot().junit_xml().is_none());
    }
}
