//! Diagnostic and error-code model shared by discovery and monitoring backends.

use std::fmt;

use crate::model::AdapterLuid;

/// Index of a diagnostic in the owning snapshot's diagnostic list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiagnosticId(pub usize);

/// Full diagnostic taxonomy; some categories are reserved for upcoming backends.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiagnosticCategory {
    Discovery,
    UnsupportedVendor,
    BackendInit,
    Driver,
    MissingDependency,
    AccessDenied,
    ProcessEnumeration,
    Configuration,
    Internal,
}

impl DiagnosticCategory {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Discovery => "Discovery",
            Self::UnsupportedVendor => "Unsupported vendor",
            Self::BackendInit => "Backend initialization",
            Self::Driver => "Driver",
            Self::MissingDependency => "Missing dependency",
            Self::AccessDenied => "Access denied",
            Self::ProcessEnumeration => "Process enumeration",
            Self::Configuration => "Configuration",
            Self::Internal => "Internal",
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Backend {
    Dxgi,
    Pdh,
    Nvml,
    System,
    Process,
}

impl Backend {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dxgi => "DXGI",
            Self::Pdh => "PDH",
            Self::Nvml => "NVML",
            Self::System => "Windows",
            Self::Process => "Process",
        }
    }
}

/// Structured error code retained for diagnostics without exposing raw OS calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    Hresult(u32),
    #[allow(dead_code)]
    Win32(u32),
    Pdh(u32),
    Nvml(String),
}

impl ErrorCode {
    pub const fn hresult(code: i32) -> Self {
        Self::Hresult(code as u32)
    }

    #[allow(dead_code)]
    pub const fn win32(code: u32) -> Self {
        Self::Win32(code)
    }

    pub const fn pdh(status: u32) -> Self {
        Self::Pdh(status)
    }

    pub fn nvml(message: impl Into<String>) -> Self {
        Self::Nvml(message.into())
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hresult(code) => write!(f, "HRESULT 0x{code:08X}"),
            Self::Win32(code) => write!(f, "Win32 error {code}"),
            Self::Pdh(status) => match pdh_status_name(*status) {
                Some(name) => write!(f, "PDH 0x{status:08X} ({name})"),
                None => write!(f, "PDH 0x{status:08X}"),
            },
            Self::Nvml(message) => write!(f, "NVML: {message}"),
        }
    }
}

/// Symbolic names for common PDH status codes used in diagnostics.
pub fn pdh_status_name(status: u32) -> Option<&'static str> {
    match status {
        0x0000_0000 => Some("PDH_CSTATUS_VALID_DATA"),
        0x0000_0001 => Some("PDH_CSTATUS_NEW_DATA"),
        0x8000_07D1 => Some("PDH_CSTATUS_NO_INSTANCE"),
        0x8000_07D2 => Some("PDH_MORE_DATA"),
        0x8000_07D5 => Some("PDH_NO_DATA"),
        0xC000_0BB8 => Some("PDH_CSTATUS_NO_OBJECT"),
        0xC000_0BB9 => Some("PDH_CSTATUS_NO_COUNTER"),
        0xC000_0BBF => Some("PDH_CSTATUS_NO_COUNTERNAME"),
        0xC000_0BC4 => Some("PDH_INVALID_PATH"),
        0xC000_0BC6 => Some("PDH_INVALID_DATA"),
        0xC000_0BDB => Some("PDH_ACCESS_DENIED"),
        _ => None,
    }
}

/// Human-readable diagnostic retained with an adapter or application snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub category: DiagnosticCategory,
    pub operation: String,
    pub code: Option<ErrorCode>,
    pub backend: Backend,
    pub adapter: Option<AdapterLuid>,
    pub message: String,
    pub os_message: Option<String>,
    pub retryable: bool,
}

impl Diagnostic {
    pub fn new(
        category: DiagnosticCategory,
        operation: impl Into<String>,
        backend: Backend,
        message: impl Into<String>,
    ) -> Self {
        Self {
            category,
            operation: operation.into(),
            code: None,
            backend,
            adapter: None,
            message: message.into(),
            os_message: None,
            retryable: false,
        }
    }

    pub fn with_code(mut self, code: ErrorCode) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_adapter(mut self, adapter: AdapterLuid) -> Self {
        self.adapter = Some(adapter);
        self
    }

    pub fn with_os_message(mut self, message: impl Into<String>) -> Self {
        self.os_message = Some(message.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// True when this diagnostic applies to the given adapter (or to all adapters).
    pub fn applies_to(&self, adapter: AdapterLuid) -> bool {
        self.adapter.is_none_or(|target| target == adapter)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} [{}] {}: {}",
            self.category.label(),
            self.backend.label(),
            self.operation,
            self.message
        )?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        if let Some(os_message) = &self.os_message {
            write!(f, " — {os_message}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_error_codes() {
        assert_eq!(
            ErrorCode::hresult(-2005270527).to_string(),
            "HRESULT 0x887A0001"
        );
        assert_eq!(ErrorCode::win32(5).to_string(), "Win32 error 5");
        assert_eq!(
            ErrorCode::pdh(0xC000_0BB8).to_string(),
            "PDH 0xC0000BB8 (PDH_CSTATUS_NO_OBJECT)"
        );
        assert_eq!(ErrorCode::pdh(0x1234_5678).to_string(), "PDH 0x12345678");
        assert_eq!(
            ErrorCode::nvml("not supported").to_string(),
            "NVML: not supported"
        );
    }

    #[test]
    fn names_common_pdh_statuses() {
        assert_eq!(pdh_status_name(0x8000_07D2), Some("PDH_MORE_DATA"));
        assert_eq!(pdh_status_name(0xC000_0BDB), Some("PDH_ACCESS_DENIED"));
        assert_eq!(pdh_status_name(0xC000_0BB9), Some("PDH_CSTATUS_NO_COUNTER"));
        assert_eq!(pdh_status_name(0xFFFF_FFFF), None);
    }

    #[test]
    fn builds_and_formats_diagnostics() {
        let luid = AdapterLuid::new(0, 0x14C41);
        let diagnostic = Diagnostic::new(
            DiagnosticCategory::BackendInit,
            "PdhAddEnglishCounterW",
            Backend::Pdh,
            "GPU adapter counter unavailable",
        )
        .with_code(ErrorCode::pdh(0xC000_0BB9))
        .with_adapter(luid)
        .with_retryable(true);

        assert!(diagnostic.applies_to(luid));
        assert!(!diagnostic.applies_to(AdapterLuid::new(0, 0x16010)));
        let text = diagnostic.to_string();
        assert!(text.contains("Backend initialization"));
        assert!(text.contains("PDH"));
        assert!(text.contains("PDH_CSTATUS_NO_COUNTER"));
    }
}
