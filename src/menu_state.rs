//! Which actions are enabled, and which carry the UAC shield, for a given elevation and device state.
//!
//! Pure functions, so the decision is tested without a window. The rule: elevation never disables anything. At
//! Medium integrity (a tray started from the Startup folder) an action that needs administrator rights runs as one
//! elevated usbipd call and is marked with the shield; elevated, it runs directly and carries no shield. What does
//! disable an action is the device state, and a device that an owner engine hands out (owner.rs): its bind, unbind,
//! attach, detach and auto-attach stay off at every level, its owner is chosen in the Owner menu. Writing the owner
//! file needs no elevation (the engine's installer grants the account write access to that one file).

/// One menu item or button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Item {
    pub enabled: bool,
    pub shield: bool,
}

/// What is known about the selected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceFacts {
    pub bound: bool,
    pub attached: bool,
    /// Handed out by the owner engine (owner::is_managed).
    pub managed: bool,
}

/// The connected tab's actions for the selected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceActions {
    pub attach: Item,
    pub detach: Item,
    pub bind: Item,
    pub bind_force: Item,
    pub unbind: Item,
    /// The Bind/Unbind button.
    pub bind_unbind: Item,
    /// The Attach/Detach button.
    pub attach_detach: Item,
    pub auto_attach: Item,
}

/// The connected tab's actions; `None` = no device selected, everything off.
pub fn device_actions(elevated: bool, device: Option<DeviceFacts>) -> DeviceActions {
    let Some(d) = device else {
        return DeviceActions::default();
    };
    let free = !d.managed;
    // An action that needs administrator rights shows the shield only when it will prompt
    let admin = |enabled: bool| Item {
        enabled,
        shield: enabled && !elevated,
    };
    let user = |enabled: bool| Item {
        enabled,
        shield: false,
    };
    // Attaching an unbound device binds it first, which needs administrator rights
    let attach = Item {
        enabled: free && !d.attached,
        shield: free && !d.attached && !d.bound && !elevated,
    };
    DeviceActions {
        attach,
        detach: user(free && d.attached),
        bind: admin(free && !d.bound),
        bind_force: admin(free && !d.bound),
        unbind: admin(free && d.bound),
        bind_unbind: admin(free),
        attach_detach: if d.attached { user(free) } else { attach },
        // The auto-attach window binds an unbound device itself and marks its own OK button
        auto_attach: user(free),
    }
}

/// A device line in the tray menu (bound devices only): toggles attach and detach.
pub fn tray_device_item(elevated: bool, device: DeviceFacts) -> Item {
    let _ = elevated; // attach --wsl and detach of a bound device need no rights
    Item {
        enabled: !device.managed,
        shield: false,
    }
}

/// A choice in the tray's Owner menu: enabled when the client has a route, whatever the elevation.
pub fn owner_choice_item(elevated: bool, selectable: bool) -> Item {
    let _ = elevated; // the owner file is written without elevation
    Item {
        enabled: selectable,
        shield: false,
    }
}

/// The persisted tab's Delete (unbind by guid): needs administrator rights.
pub fn persisted_delete(elevated: bool, selected: bool) -> Item {
    Item {
        enabled: selected,
        shield: selected && !elevated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEDIUM: bool = false;
    const HIGH: bool = true;

    fn dev(bound: bool, attached: bool, managed: bool) -> Option<DeviceFacts> {
        Some(DeviceFacts {
            bound,
            attached,
            managed,
        })
    }

    fn on(shield: bool) -> Item {
        Item {
            enabled: true,
            shield,
        }
    }

    const OFF: Item = Item {
        enabled: false,
        shield: false,
    };

    #[test]
    fn medium_enables_bind_attach_detach_with_the_shield() {
        // unbound: bind and attach (which binds first) enabled and prompting
        let a = device_actions(MEDIUM, dev(false, false, false));
        assert_eq!(a.bind, on(true));
        assert_eq!(a.bind_force, on(true));
        assert_eq!(a.attach, on(true));
        assert_eq!(a.attach_detach, on(true));
        assert_eq!(a.bind_unbind, on(true));
        assert_eq!(a.unbind, OFF);
        assert_eq!(a.detach, OFF);
        assert_eq!(a.auto_attach, on(false));
        // bound: attach enabled without a prompt, unbind enabled and prompting
        let a = device_actions(MEDIUM, dev(true, false, false));
        assert_eq!(a.attach, on(false));
        assert_eq!(a.attach_detach, on(false));
        assert_eq!(a.unbind, on(true));
        assert_eq!(a.bind, OFF);
        // attached: detach enabled, no prompt
        let a = device_actions(MEDIUM, dev(true, true, false));
        assert_eq!(a.detach, on(false));
        assert_eq!(a.attach_detach, on(false));
        assert_eq!(a.attach, OFF);
        assert_eq!(a.unbind, on(true));
    }

    #[test]
    fn high_enables_the_same_items_without_the_shield() {
        for (bound, attached) in [(false, false), (true, false), (true, true)] {
            let medium = device_actions(MEDIUM, dev(bound, attached, false));
            let high = device_actions(HIGH, dev(bound, attached, false));
            let pairs = [
                (medium.attach, high.attach),
                (medium.detach, high.detach),
                (medium.bind, high.bind),
                (medium.bind_force, high.bind_force),
                (medium.unbind, high.unbind),
                (medium.bind_unbind, high.bind_unbind),
                (medium.attach_detach, high.attach_detach),
                (medium.auto_attach, high.auto_attach),
            ];
            for (m, h) in pairs {
                assert_eq!(m.enabled, h.enabled, "elevation must not change enabled");
                assert!(!h.shield, "no shield when elevated");
            }
        }
        assert_eq!(
            device_actions(HIGH, dev(false, false, false)).bind,
            on(false)
        );
    }

    #[test]
    fn managed_device_stays_off_at_every_level() {
        for elevated in [MEDIUM, HIGH] {
            for (bound, attached) in [(false, false), (true, false), (true, true)] {
                let a = device_actions(elevated, dev(bound, attached, true));
                for i in [
                    a.attach,
                    a.detach,
                    a.bind,
                    a.bind_force,
                    a.unbind,
                    a.bind_unbind,
                    a.attach_detach,
                    a.auto_attach,
                ] {
                    assert_eq!(i, OFF);
                }
                let d = dev(bound, attached, true).unwrap();
                assert!(!tray_device_item(elevated, d).enabled);
            }
        }
    }

    #[test]
    fn nothing_selected_is_all_off() {
        assert_eq!(device_actions(MEDIUM, None), DeviceActions::default());
        assert_eq!(device_actions(HIGH, None), DeviceActions::default());
    }

    #[test]
    fn tray_and_owner_items_enabled_at_medium() {
        let free = DeviceFacts {
            bound: true,
            attached: false,
            managed: false,
        };
        assert_eq!(tray_device_item(MEDIUM, free), on(false));
        assert_eq!(
            tray_device_item(
                MEDIUM,
                DeviceFacts {
                    attached: true,
                    ..free
                }
            ),
            on(false)
        );
        assert_eq!(tray_device_item(HIGH, free), on(false));
        // owner: auto, host and routed clients enabled at Medium and High; a client without a route is not
        for elevated in [MEDIUM, HIGH] {
            assert_eq!(owner_choice_item(elevated, true), on(false));
            assert_eq!(owner_choice_item(elevated, false), OFF);
        }
    }

    #[test]
    fn owner_menu_at_medium_from_real_choices() {
        let clients: std::collections::BTreeMap<String, crate::owner::Client> =
            serde_json::from_str(
                r#"{"sb":{"backend":"firewall"},"gentoo":{"backend":"hvsock"},"dev":{"backend":"none"}}"#,
            )
            .unwrap();
        let enabled: Vec<(String, bool)> = crate::owner::choices(&clients)
            .into_iter()
            .map(|c| (c.name, owner_choice_item(MEDIUM, c.selectable).enabled))
            .collect();
        assert_eq!(
            enabled,
            [
                ("auto".to_string(), true),
                ("host".to_string(), true),
                ("dev".to_string(), false),
                ("gentoo".to_string(), true),
                ("sb".to_string(), true),
            ]
        );
    }

    #[test]
    fn persisted_delete_item() {
        assert_eq!(persisted_delete(MEDIUM, true), on(true));
        assert_eq!(persisted_delete(HIGH, true), on(false));
        assert_eq!(persisted_delete(MEDIUM, false), OFF);
    }
}
