#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitCode {
    Success,
    GateFailed,
    LintFailed,
    LintUnknown,
    ProveFailed,
    DoctorFailed,
    TooLate,
    Usage,
    UnknownId,
    SubmissionConflict,
    UnknownProfile,
    DeclInvalid,
    DaemonUnreachable,
    DaemonOwned,
    OutcomeUnknown,
    ResultTruncated,
    Internal,
    ResourceInterrupted,
    Queued,
    InputsFull,
    Maintenance,
    Preempted,
    VersionSkew,
    Forbidden,
    TokenRequired,
    Deadline,
    SpawnFailed,
    NotExecutable,
    NotFound,
    Cancelled,
    Command(i32),
}

impl ExitCode {
    pub const fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::GateFailed
            | Self::LintFailed
            | Self::ProveFailed
            | Self::DoctorFailed
            | Self::TooLate => 1,
            Self::Usage | Self::SubmissionConflict | Self::UnknownId | Self::UnknownProfile => 64,
            Self::DeclInvalid => 65,
            Self::DaemonUnreachable | Self::DaemonOwned => 69,
            Self::OutcomeUnknown => 72,
            Self::Internal | Self::LintUnknown | Self::ResultTruncated => 70,
            Self::ResourceInterrupted => 71,
            Self::Queued | Self::InputsFull | Self::Maintenance => 75,
            Self::Preempted => 76,
            Self::Forbidden | Self::TokenRequired => 77,
            Self::VersionSkew => 78,
            Self::Deadline => 124,
            Self::SpawnFailed => 125,
            Self::NotExecutable => 126,
            Self::NotFound => 127,
            Self::Cancelled => 130,
            Self::Command(code) => code,
        }
    }

    pub const fn slug(self) -> Option<&'static str> {
        match self {
            Self::Success | Self::Command(_) => None,
            Self::GateFailed => Some("gate_failed"),
            Self::LintFailed => Some("lint_failed"),
            Self::LintUnknown => Some("lint_unknown"),
            Self::ProveFailed => Some("prove_failed"),
            Self::DoctorFailed => Some("doctor_failed"),
            Self::TooLate => Some("too_late"),
            Self::Usage => Some("usage"),
            Self::UnknownId => Some("unknown_id"),
            Self::SubmissionConflict => Some("submission_conflict"),
            Self::UnknownProfile => Some("unknown_profile"),
            Self::DeclInvalid => Some("decl_invalid"),
            Self::DaemonUnreachable => Some("daemon_unreachable"),
            Self::DaemonOwned => Some("daemon_owned"),
            Self::OutcomeUnknown => Some("outcome_unknown"),
            Self::ResultTruncated => Some("result_truncated"),
            Self::Internal => Some("internal"),
            Self::ResourceInterrupted => Some("resource_interrupted"),
            Self::Queued => Some("queued"),
            Self::InputsFull => Some("inputs_full"),
            Self::Maintenance => Some("maintenance"),
            Self::Preempted => Some("preempted"),
            Self::VersionSkew => Some("version_skew"),
            Self::Forbidden => Some("forbidden"),
            Self::TokenRequired => Some("token_required"),
            Self::Deadline => Some("deadline"),
            Self::SpawnFailed => Some("spawn_failed"),
            Self::NotExecutable => Some("not_executable"),
            Self::NotFound => Some("not_found"),
            Self::Cancelled => Some("cancelled"),
        }
    }

    pub fn for_error_code(slug: &str) -> Self {
        match slug {
            "gate_failed" => Self::GateFailed,
            "lint_failed" => Self::LintFailed,
            "lint_unknown" => Self::LintUnknown,
            "prove_failed" => Self::ProveFailed,
            "doctor_failed" => Self::DoctorFailed,
            "too_late" => Self::TooLate,
            "usage" | "bad_request" => Self::Usage,
            "unknown_id" => Self::UnknownId,
            "submission_conflict" => Self::SubmissionConflict,
            "unknown_profile" => Self::UnknownProfile,
            "decl_invalid" => Self::DeclInvalid,
            "daemon_unreachable" => Self::DaemonUnreachable,
            "daemon_owned" => Self::DaemonOwned,
            "outcome_unknown" => Self::OutcomeUnknown,
            "result_truncated" => Self::ResultTruncated,
            "resource_interrupted" => Self::ResourceInterrupted,
            "queued" => Self::Queued,
            "inputs_full" => Self::InputsFull,
            "maintenance" => Self::Maintenance,
            "preempted" => Self::Preempted,
            "version_skew" => Self::VersionSkew,
            "forbidden" => Self::Forbidden,
            "token_required" => Self::TokenRequired,
            "deadline" => Self::Deadline,
            "spawn_failed" => Self::SpawnFailed,
            "not_executable" => Self::NotExecutable,
            "not_found" => Self::NotFound,
            "cancelled" => Self::Cancelled,
            _ => Self::Internal,
        }
    }
}

pub fn for_error_code(slug: &str) -> ExitCode {
    ExitCode::for_error_code(slug)
}
