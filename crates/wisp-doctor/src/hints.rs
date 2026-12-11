use wisp_core::ErrorCode;

/// What to tell the user next for an error code from wispd or a client.
pub fn hint_for_code(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::IpcUnavailable => Some("Run `wisp start` to start wispd."),
        ErrorCode::IpcVersionMismatch => {
            Some("wisp and wispd come from different Wisp versions; reinstall Wisp.")
        }
        ErrorCode::IpcTimeout => Some("wispd is busy or hangs; see `wisp logs --daemon`."),
        ErrorCode::PermissionDenied => Some(
            "The control pipe belongs to another account. Sign out other sessions that run Wisp.",
        ),
        ErrorCode::EngineFailed | ErrorCode::EngineStartTimeout | ErrorCode::AgentProtocol => {
            Some("See `wisp logs --engine`, and run `wisp doctor`.")
        }
        ErrorCode::WslMissing
        | ErrorCode::WslTooOld
        | ErrorCode::VirtualizationDisabled
        | ErrorCode::DistroMissing
        | ErrorCode::Conflict => Some("Run `wisp doctor` for details."),
        _ => None,
    }
}
