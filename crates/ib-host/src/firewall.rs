//! Whether the OS firewall keeps tablets from connecting to this program
//! (ADR-0017). Not a problem any more: the computer dials the tablet. But a
//! tablet that can't reach the computer needs its code typed here, so the
//! pairing screens say so. Read without admin rights; `None` where the
//! firewall can't be read (other systems, an error).

/// A firewall rule for this program, as far as the decision needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the firewall's own yes/no properties of a rule"
)]
pub struct Rule {
    pub inbound: bool,
    pub block: bool,
    pub enabled: bool,
    /// The profiles it applies to (Windows' `NET_FW_PROFILE2_*` bits).
    pub profiles: i32,
    /// Whether it covers UDP (QUIC), alone or with every protocol.
    pub udp: bool,
}

/// A network profile in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub bit: i32,
    pub enabled: bool,
    /// Whether incoming connections no rule allows are blocked (the default).
    pub default_block: bool,
    /// "Block all incoming connections, including those in the list of
    /// allowed apps".
    pub block_all: bool,
}

/// Whether incoming UDP to the program is blocked on any profile in use.
/// Block rules win over allow rules; with neither, the profile's default
/// decides.
pub fn blocks_incoming(profiles: &[Profile], rules: &[Rule]) -> bool {
    profiles.iter().filter(|p| p.enabled).any(|p| {
        let applies = |r: &&Rule| r.enabled && r.inbound && r.udp && r.profiles & p.bit != 0;
        let blocked = rules.iter().filter(applies).any(|r| r.block);
        let allowed = rules.iter().filter(applies).any(|r| !r.block);
        p.block_all || blocked || (p.default_block && !allowed)
    })
}

/// Whether the firewall blocks incoming connections to this program.
pub fn incoming_blocked() -> Option<bool> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        match windows_fw::read(&exe) {
            Ok((profiles, rules)) => Some(blocks_incoming(&profiles, &rules)),
            Err(e) => {
                tracing::debug!("couldn't read the firewall rules: {e}");
                None
            }
        }
    }
    #[cfg(not(windows))]
    None
}

/// [`incoming_blocked`] off the async threads (reading the rules takes a
/// few milliseconds).
pub async fn incoming_blocked_now() -> Option<bool> {
    tokio::task::spawn_blocking(incoming_blocked)
        .await
        .ok()
        .flatten()
}

/// What the pairing screens say when [`incoming_blocked`]: nothing is
/// wrong, but a tablet that can't connect needs its code typed on the
/// computer (each screen adds where).
pub const BLOCKED_HINT: &str = "The firewall keeps tablets from connecting to this computer on \
     this network. That's fine: Inkbridge connects to the tablet instead. If the tablet can't \
     connect after scanning, it shows a short code after a few seconds.";

#[cfg(windows)]
mod windows_fw {
    use super::{Profile, Rule};
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, NET_FW_ACTION_BLOCK, NET_FW_PROFILE_TYPE2,
        NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC,
        NET_FW_RULE_DIR_IN, NetFwPolicy2,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IDispatch,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::Interface;

    /// `NET_FW_IP_PROTOCOL_UDP`, and 256 for every protocol.
    const UDP: i32 = 17;
    const ANY_PROTOCOL: i32 = 256;

    /// The profiles in use and the rules for `exe`.
    pub fn read(exe: &std::path::Path) -> windows::core::Result<(Vec<Profile>, Vec<Rule>)> {
        let exe = exe.to_string_lossy().to_lowercase();
        // SAFETY: COM initialisation is idempotent per thread; every other
        // call is a method on a live interface, with results checked. The
        // VARIANTs are owned here and dropped (cleared) after use.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let policy: INetFwPolicy2 =
                CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            let current = policy.CurrentProfileTypes()?;
            let mut profiles = Vec::new();
            for p in [
                NET_FW_PROFILE2_DOMAIN,
                NET_FW_PROFILE2_PRIVATE,
                NET_FW_PROFILE2_PUBLIC,
            ] {
                if current & p.0 != 0 {
                    profiles.push(profile(&policy, p)?);
                }
            }
            let all: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
            let mut rules = Vec::new();
            loop {
                let mut item = [VARIANT::default()];
                let mut fetched = 0u32;
                let _ = all.Next(&mut item, &mut fetched);
                if fetched == 0 {
                    break;
                }
                let Ok(rule) = IDispatch::try_from(&item[0]).and_then(|d| d.cast::<INetFwRule>())
                else {
                    continue;
                };
                let app = rule.ApplicationName().map(|a| a.to_string().to_lowercase());
                if app.is_ok_and(|a| a == exe) {
                    let protocol = rule.Protocol()?;
                    rules.push(Rule {
                        inbound: rule.Direction()? == NET_FW_RULE_DIR_IN,
                        block: rule.Action()? == NET_FW_ACTION_BLOCK,
                        enabled: rule.Enabled()?.as_bool(),
                        profiles: rule.Profiles()?,
                        udp: protocol == UDP || protocol == ANY_PROTOCOL,
                    });
                }
            }
            Ok((profiles, rules))
        }
    }

    /// # Safety
    /// `policy` is a live firewall policy.
    unsafe fn profile(
        policy: &INetFwPolicy2,
        p: NET_FW_PROFILE_TYPE2,
    ) -> windows::core::Result<Profile> {
        // SAFETY: methods on a live interface, as the caller ensures.
        unsafe {
            Ok(Profile {
                bit: p.0,
                enabled: policy.get_FirewallEnabled(p)?.as_bool(),
                default_block: policy.get_DefaultInboundAction(p)? == NET_FW_ACTION_BLOCK,
                block_all: policy.get_BlockAllInboundTraffic(p)?.as_bool(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOMAIN: i32 = 1;
    const PRIVATE: i32 = 2;

    fn profile(bit: i32) -> Profile {
        Profile {
            bit,
            enabled: true,
            default_block: true,
            block_all: false,
        }
    }

    fn rule(block: bool, profiles: i32) -> Rule {
        Rule {
            inbound: true,
            block,
            enabled: true,
            profiles,
            udp: true,
        }
    }

    #[test]
    fn a_block_rule_blocks_even_beside_an_allow_rule() {
        let rules = [rule(false, DOMAIN), rule(true, DOMAIN)];
        assert!(blocks_incoming(&[profile(DOMAIN)], &rules));
    }

    #[test]
    fn with_no_rule_the_profiles_default_decides() {
        assert!(blocks_incoming(&[profile(DOMAIN)], &[]));
        let open = Profile {
            default_block: false,
            ..profile(DOMAIN)
        };
        assert!(!blocks_incoming(&[open], &[]));
    }

    #[test]
    fn an_allow_rule_for_the_profile_in_use_lets_tablets_in() {
        assert!(!blocks_incoming(&[profile(DOMAIN)], &[rule(false, DOMAIN)]));
        assert!(
            blocks_incoming(&[profile(DOMAIN)], &[rule(false, PRIVATE)]),
            "allowed on another profile only"
        );
    }

    #[test]
    fn rules_that_dont_apply_are_left_out() {
        let off = Rule {
            enabled: false,
            ..rule(true, DOMAIN)
        };
        let outbound = Rule {
            inbound: false,
            ..rule(true, DOMAIN)
        };
        let tcp = Rule {
            udp: false,
            ..rule(true, DOMAIN)
        };
        let allow = rule(false, DOMAIN);
        assert!(!blocks_incoming(
            &[profile(DOMAIN)],
            &[off, outbound, tcp, allow]
        ));
    }

    #[test]
    fn block_all_or_a_disabled_firewall_win() {
        let all = Profile {
            block_all: true,
            ..profile(DOMAIN)
        };
        assert!(blocks_incoming(&[all], &[rule(false, DOMAIN)]));
        let off = Profile {
            enabled: false,
            ..profile(DOMAIN)
        };
        assert!(!blocks_incoming(&[off], &[rule(true, DOMAIN)]));
    }

    /// Reads this machine's firewall; changes nothing. On Windows:
    /// `cargo test -p ib-host -- --ignored --nocapture firewall_is_read`.
    #[test]
    #[ignore = "reads the real firewall"]
    fn the_firewall_is_read() {
        println!("incoming blocked: {:?}", incoming_blocked());
    }
}
