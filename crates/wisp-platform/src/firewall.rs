//! Read-only Windows Firewall profile defaults. These do not describe individual ports.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirewallProfile {
    pub name: &'static str,
    pub inbound: InboundPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundPolicy {
    Disabled,
    BlockAll,
    BlockByDefault,
    AllowByDefault,
}

#[cfg(not(windows))]
pub fn active_profiles() -> std::io::Result<Vec<FirewallProfile>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
pub fn active_profiles() -> std::io::Result<Vec<FirewallProfile>> {
    native::profiles().map_err(std::io::Error::other)
}

#[cfg(windows)]
mod native {
    #![allow(unsafe_code)]

    use windows::Win32::{
        NetworkManagement::WindowsFirewall::{
            INetFwPolicy2, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_PROFILE2_DOMAIN,
            NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NetFwPolicy2,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
    };

    use super::{FirewallProfile, InboundPolicy};

    struct Apartment;

    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances one successful CoInitializeEx on this thread, including S_FALSE.
            unsafe { CoUninitialize() };
        }
    }

    pub(super) fn profiles() -> windows::core::Result<Vec<FirewallProfile>> {
        // SAFETY: reserved argument is null. The guard outlives all COM interfaces on this thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        let _apartment = Apartment;
        // SAFETY: COM is initialized and the policy object stays in this apartment.
        let policy: INetFwPolicy2 =
            unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }?;
        // SAFETY: the interface is live and returns a bit mask by value.
        let active = unsafe { policy.CurrentProfileTypes() }?;
        let mut profiles = Vec::new();
        for (name, kind) in [
            ("Domain", NET_FW_PROFILE2_DOMAIN),
            ("Private", NET_FW_PROFILE2_PRIVATE),
            ("Public", NET_FW_PROFILE2_PUBLIC),
        ] {
            if active & kind.0 == 0 {
                continue;
            }
            // SAFETY: each getter receives a single active profile on the same live interface.
            let inbound = unsafe {
                if !policy.get_FirewallEnabled(kind)?.as_bool() {
                    InboundPolicy::Disabled
                } else if policy.get_BlockAllInboundTraffic(kind)?.as_bool() {
                    InboundPolicy::BlockAll
                } else {
                    match policy.get_DefaultInboundAction(kind)? {
                        NET_FW_ACTION_BLOCK => InboundPolicy::BlockByDefault,
                        NET_FW_ACTION_ALLOW => InboundPolicy::AllowByDefault,
                        _ => return Err(windows::Win32::Foundation::E_UNEXPECTED.into()),
                    }
                }
            };
            profiles.push(FirewallProfile { name, inbound });
        }
        Ok(profiles)
    }
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "reads active Windows Firewall profiles on a connected host"]
fn reads_active_firewall_profiles() {
    let profiles = active_profiles().unwrap();
    assert!(!profiles.is_empty());
    let mut names = std::collections::HashSet::new();
    for profile in profiles {
        assert!(names.insert(profile.name));
    }
}
