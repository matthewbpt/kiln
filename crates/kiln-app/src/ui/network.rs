//! Settings → Network access: this computer's server, as T3's desktop settings show it. The
//! addresses it answers on, a switch for letting other devices connect, built-in Tailscale
//! (Kiln-only), a pairing link with a QR code for the T3 mobile app, and the paired devices with
//! revoke.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::network::{
    Address, AddressKind, BuiltInTailscale, Hosting, NetworkAccess, PairedDevice, PendingPairing,
    TailnetState, last_seen,
};
use crate::model::{Command, CreatedPairing};
use crate::theme::{ActiveTokens as _, Tokens};

/// What the section remembers between renders.
#[derive(Default)]
pub(super) struct NetworkUi {
    /// The address a pairing link is made for (a server address's URL); the default when `None`.
    pub address: Option<String>,
    /// A pairing link was asked for and has not come back.
    pub creating: bool,
    /// Built-in Tailscale's device name field, made when first shown.
    pub device_name: Option<DeviceNameField>,
}

pub(super) struct DeviceNameField {
    input: Entity<InputState>,
    /// The name the server has, which the field shows unless being edited.
    shown: String,
    _subscription: Subscription,
}

/// The QR code's modules, row by row (`true` is dark), or `None` when the text does not fit.
pub fn qr_modules(text: &str) -> Option<Vec<Vec<bool>>> {
    let code =
        qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M).ok()?;
    let width = code.width();
    let colors = code.to_colors();
    Some(
        colors
            .chunks(width)
            .map(|row| row.iter().map(|c| *c == qrcode::Color::Dark).collect())
            .collect(),
    )
}

/// Paints `modules` dark on white with the standard four-module quiet zone, filling `bounds`.
fn paint_qr(bounds: Bounds<Pixels>, modules: &[Vec<bool>], window: &mut Window) {
    const QUIET: f32 = 4.;
    let size_in_modules = modules.len() as f32 + 2. * QUIET;
    let side = f32::from(bounds.size.width.min(bounds.size.height));
    // Whole pixels per module keep the edges sharp.
    let module = (side / size_in_modules).floor().max(1.);
    let total = module * size_in_modules;
    let origin = point(
        bounds.origin.x + px((f32::from(bounds.size.width) - total) / 2.),
        bounds.origin.y + px((f32::from(bounds.size.height) - total) / 2.),
    );
    window.paint_quad(fill(
        Bounds::new(origin, size(px(total), px(total))),
        white(),
    ));
    for (y, row) in modules.iter().enumerate() {
        for (x, dark) in row.iter().enumerate() {
            if *dark {
                window.paint_quad(fill(
                    Bounds::new(
                        point(
                            origin.x + px((x as f32 + QUIET) * module),
                            origin.y + px((y as f32 + QUIET) * module),
                        ),
                        size(px(module), px(module)),
                    ),
                    black(),
                ));
            }
        }
    }
}

fn qr_element(text: &str, side: f32) -> Option<impl IntoElement + use<>> {
    let modules = std::sync::Arc::new(qr_modules(text)?);
    Some(
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| paint_qr(bounds, &modules, window),
        )
        .size(px(side)),
    )
}

/// Built-in Tailscale: its switch, what the device is doing, and the sign-in button while it waits
/// for a login. Its address joins the address list once it serves.
fn render_tailscale(
    tailscale: &BuiltInTailscale,
    fixed: Option<&'static str>,
    device_name: Entity<InputState>,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let hint = |text: String| {
        div()
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(text)
    };
    let detail = if tailscale.enabled || tailscale.state != TailnetState::Off {
        tailscale.state.describe()
    } else {
        format!(
            "Puts this server on your tailnet as its own device, `{}`, with an HTTPS address, \
             without installing Tailscale. Your tailnet needs MagicDNS and HTTPS certificates.",
            tailscale.hostname
        )
    };
    let failed = matches!(tailscale.state, TailnetState::Failed { .. });
    let sign_in = match &tailscale.state {
        TailnetState::SignIn { url: Some(url) } => Some(url.clone()),
        _ => None,
    };
    div()
        .id("tailscale-settings")
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().child("Built-in Tailscale"))
                        .child(if failed {
                            div()
                                .text_xs()
                                .text_color(tokens.error_foreground)
                                .child(detail)
                        } else {
                            hint(detail)
                        })
                        .children(fixed.map(|reason| {
                            div()
                                .id("tailscale-fixed")
                                .test_support()
                                .child(hint(reason.to_owned()))
                        })),
                )
                .child(
                    Switch::new("tailscale-switch")
                        .accessibility_label("Built-in Tailscale")
                        .checked(tailscale.enabled)
                        .disabled(!tailscale.can_toggle)
                        .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                            this.backend
                                .execute(Command::SetBuiltInTailscale { enabled: *enabled });
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().text_sm().child("Device name"))
                .child(
                    div()
                        .id("tailscale-device-name")
                        .test_support()
                        .w(px(220.))
                        .child(
                            Input::new(&device_name)
                                .small()
                                .aria_label("Tailscale device name")
                                .disabled(!tailscale.can_toggle),
                        ),
                )
                .child(hint(format!("{}.<tailnet>.ts.net", tailscale.hostname))),
        )
        .when_some(sign_in, |d, url| {
            d.child(
                div().flex().child(
                    Button::new("tailscale-sign-in")
                        .primary()
                        .small()
                        .icon(IconName::ExternalLink)
                        .label("Sign in to Tailscale")
                        .tooltip(url.clone())
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                ),
            )
        })
        .into_any_element()
}

impl Workspace {
    /// The section, or `None` when this app has no server of its own (demo).
    /// The device name field, showing `hostname` unless it is being edited. Enter or leaving the
    /// field saves a changed name; an empty one goes back to `kiln-<this machine>`.
    fn device_name_input(
        &mut self,
        hostname: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(field) = &mut self.network_ui.device_name {
            if field.shown != hostname {
                field.shown = hostname.to_owned();
                field.input.update(cx, |input, cx| {
                    input.set_value(hostname.to_owned(), window, cx)
                });
            }
            return field.input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("kiln-<this machine>")
                .default_value(hostname.to_owned())
        });
        let subscription =
            cx.subscribe_in(&input, window, |this, input, event: &InputEvent, _, cx| {
                if !matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    return;
                }
                let name = input.read(cx).value().trim().to_owned();
                let shown = this
                    .network_ui
                    .device_name
                    .as_ref()
                    .map(|f| f.shown.as_str());
                if Some(name.as_str()) != shown {
                    this.backend.execute(Command::SetTailscaleHostname { name });
                }
            });
        self.network_ui.device_name = Some(DeviceNameField {
            input: input.clone(),
            shown: hostname.to_owned(),
            _subscription: subscription,
        });
        input
    }

    pub(super) fn render_network_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let network = self.state.network_access()?.clone();
        let tokens = *cx.tokens();
        let created = self.state.created_pairing().cloned();
        if self.network_ui.creating && created.is_some() {
            self.network_ui.creating = false;
        }

        let heading = div()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(tokens.muted_foreground)
            .child("NETWORK ACCESS");
        let hint = |text: String| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };

        let summary = match network.hosting {
            Hosting::Embedded => format!(
                "This app runs the server, on port {}. {}",
                network.port,
                if network.remote_access {
                    "Devices on your network can pair with it."
                } else {
                    "Only this computer can connect."
                }
            ),
            Hosting::Attached if network.started_by_app => format!(
                "This computer's server runs on port {}, apart from the app.",
                network.port
            ),
            Hosting::Attached => format!(
                "A kiln-server on port {} is running this computer's server.",
                network.port
            ),
            Hosting::Stopped => "The server is not running.".to_owned(),
        };

        let (hint_id, toggle_hint) = match network.access_is_fixed() {
            Some(reason) => ("network-access-fixed", reason),
            None => (
                "network-access-hint",
                "Lets the T3 mobile app and other machines pair with this computer over your \
                 network or Tailscale. Switching keeps running turns and connected devices.",
            ),
        };
        let toggle_hint = div()
            .id(hint_id)
            .test_support()
            .child(hint(toggle_hint.to_owned()));
        let toggle = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().child(if network.switching {
                        "Switching…"
                    } else {
                        "Allow other devices to connect"
                    }))
                    .child(toggle_hint),
            )
            .child(
                Switch::new("network-access-switch")
                    .accessibility_label("Allow other devices to connect")
                    .checked(network.remote_access)
                    .disabled(!network.can_toggle())
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.backend
                            .execute(Command::SetRemoteAccess { enabled: *enabled });
                        cx.notify();
                    })),
            );

        let tailscale = network.tailscale.as_ref().map(|tailscale| {
            let device_name = self.device_name_input(&tailscale.hostname, window, cx);
            let fixed = network.tailscale_is_fixed();
            render_tailscale(tailscale, fixed, device_name, &tokens, cx)
        });
        let mut section = div()
            .id("settings-network-access")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(heading)
            .child(hint(summary))
            .when_some(network.notice.clone(), |d, notice| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_xs()
                        .bg(tokens.warning_surface)
                        .text_color(tokens.warning_foreground)
                        .child(notice),
                )
            })
            .child(toggle)
            .children(tailscale);

        if network.hosting != Hosting::Stopped {
            section = section.child(self.render_addresses(&network, &tokens, cx));
            section = section.child(self.render_pairing(&network, created.as_ref(), &tokens, cx));
            section = section.child(self.render_devices(&network, &tokens, cx));
        }
        Some(section.into_any_element())
    }

    /// The address pairing links are made for: the pick, if it is still one of the server's.
    fn pairing_address<'a>(&self, network: &'a NetworkAccess) -> Option<&'a Address> {
        self.network_ui
            .address
            .as_ref()
            .and_then(|url| network.addresses.iter().find(|a| &a.url == url))
            .or_else(|| network.default_address())
    }

    fn render_addresses(
        &mut self,
        network: &NetworkAccess,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chosen = self.pairing_address(network).map(|a| a.url.clone());
        let mut list = div().flex().flex_col().gap_1();
        for address in &network.addresses {
            let selected = chosen.as_deref() == Some(address.url.as_str());
            let (pick, copy) = (address.url.clone(), address.url.clone());
            list = list.child(
                div()
                    .id(SharedString::from(format!("address-{}", address.url)))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(if selected {
                        tokens.primary
                    } else {
                        tokens.border
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.network_ui.address = Some(pick.clone());
                        cx.notify();
                    }))
                    .child(
                        Icon::new(match address.kind {
                            AddressKind::ThisMachine => IconName::HardDrive,
                            _ => IconName::Globe,
                        })
                        .small(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().child(address.label.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(crate::theme::mono_font())
                                    .text_color(tokens.muted_foreground)
                                    .child(address.url.clone()),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("copy-address-{}", address.url)))
                            .ghost()
                            .small()
                            .label("Copy")
                            .accessibility_label(format!("Copy address {}", address.url))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_text(&copy, "Address copied", cx);
                            })),
                    ),
            );
        }
        let mut block = div().flex().flex_col().gap_1().child(
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child("Addresses (pick the one a pairing link uses)"),
        );
        block = block.child(list);
        if !network.remote_access && network.access_is_fixed().is_none() {
            block = block.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Turn on network access to get local network and Tailscale addresses."),
            );
        }
        block
    }

    fn render_pairing(
        &mut self,
        network: &NetworkAccess,
        created: Option<&Result<CreatedPairing, String>>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let address = self.pairing_address(network).cloned();
        let creating = self.network_ui.creating;
        let create = Button::new("create-pairing-link")
            .primary()
            .small()
            .icon(IconName::Plus)
            .label(if creating {
                "Creating…"
            } else {
                "Create pairing link"
            })
            .disabled(creating || address.is_none())
            .on_click(cx.listener({
                let base_url = address.as_ref().map(|a| a.url.clone());
                move |this, _, _, cx| {
                    let Some(base_url) = base_url.clone() else {
                        return;
                    };
                    this.state.clear_created_pairing();
                    this.network_ui.creating = true;
                    this.backend
                        .execute(Command::CreatePairingLink { base_url });
                    cx.notify();
                }
            }));
        let mut block = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Pair another device: scan the QR code with the T3 mobile app, or paste the link into Kiln or T3 Code on another computer."),
            )
            .child(div().flex().child(create));

        match created {
            Some(Err(message)) => {
                block = block.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .child(message.clone()),
                );
            }
            Some(Ok(pairing)) => {
                block = block.child(self.render_created(pairing, network, tokens, cx))
            }
            None => {}
        }

        if !network.pending.is_empty() {
            let mut pending = div().flex().flex_col().gap_1();
            for link in &network.pending {
                pending = pending.child(self.render_pending(link, tokens, cx));
            }
            block = block.child(pending);
        }
        block
    }

    fn render_created(
        &mut self,
        pairing: &CreatedPairing,
        network: &NetworkAccess,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loopback = network
            .addresses
            .iter()
            .any(|a| a.kind == AddressKind::ThisMachine && a.url == pairing.base_url);
        let minutes = (pairing.expires_at - chrono::Utc::now())
            .num_minutes()
            .max(0);
        let (url, app_link) = (pairing.url.clone(), pairing.app_link.clone());
        div()
            .id("pairing-link")
            .test_support()
            .flex()
            .gap_4()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .when_some(qr_element(&pairing.url, 188.), |d, qr| {
                d.child(div().flex_none().child(qr))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::theme::mono_font())
                            .truncate()
                            .child(pairing.url.clone()),
                    )
                    .child(
                        div().text_xs().text_color(tokens.muted_foreground).child(format!(
                            "One use. Expires in {minutes} min."
                        )),
                    )
                    .when(loopback, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(tokens.warning_foreground)
                                .child("This link points at this computer only. Turn on network access and pick a network address for a phone."),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("copy-pairing-url")
                                    .outline()
                                    .small()
                                    .label("Copy link")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&url, "Pairing link copied", cx)
                                    })),
                            )
                            .child(
                                Button::new("copy-pairing-app-link")
                                    .outline()
                                    .small()
                                    .label("Copy app link")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&app_link, "App link copied", cx)
                                    })),
                            )
                            .child(
                                Button::new("dismiss-pairing-link")
                                    .ghost()
                                    .small()
                                    .label("Done")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.clear_created_pairing();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }

    fn render_pending(
        &self,
        link: &PendingPairing,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let minutes = (link.expires_at - chrono::Utc::now()).num_minutes().max(0);
        let id = link.id.clone();
        div()
            .id(SharedString::from(format!("pending-{id}")))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .child(
                        div().child(
                            link.label
                                .clone()
                                .unwrap_or_else(|| "Pairing link".to_owned()),
                        ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(format!("Unused · expires in {minutes} min")),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("cancel-pending-{id}")))
                    .ghost()
                    .small()
                    .danger()
                    .label("Cancel")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.backend
                            .execute(Command::RevokePairingLink { id: id.clone() });
                        cx.notify();
                    })),
            )
    }

    fn render_devices(
        &mut self,
        network: &NetworkAccess,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut list = div().flex().flex_col().gap_1();
        for device in &network.devices {
            list = list.child(self.render_device(device, tokens, cx));
        }
        let others = network.other_devices();
        div()
            .id("paired-devices")
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("Paired devices"),
                    )
                    .when(others > 1, |d| {
                        d.child(
                            Button::new("revoke-other-devices")
                                .ghost()
                                .small()
                                .danger()
                                .label("Revoke all others")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.backend.execute(Command::RevokeOtherDevices);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(list)
            .when_some(network.devices_error.clone(), |d, error| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.error_foreground)
                        .child(format!("Could not read the device list: {error}")),
                )
            })
            .when(
                network.devices.is_empty() && network.devices_error.is_none(),
                |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("No paired devices yet."),
                    )
                },
            )
    }

    fn render_device(
        &self,
        device: &PairedDevice,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = device.session_id.clone();
        let detail = [
            Some(device.device_type.clone()),
            device.os.clone(),
            Some(last_seen(device, chrono::Utc::now())),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        div()
            .id(SharedString::from(format!("device-{id}")))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .child(
                div()
                    .flex_none()
                    .size(px(8.))
                    .rounded_full()
                    .bg(if device.connected {
                        tokens.success
                    } else {
                        tokens.muted_foreground
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(device.label.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(detail),
                    ),
            )
            .child(if device.current {
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("This app")
                    .into_any_element()
            } else {
                Button::new(SharedString::from(format!("revoke-{id}")))
                    .ghost()
                    .small()
                    .danger()
                    .label("Revoke")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.backend.execute(Command::RevokeDevice {
                            session_id: id.clone(),
                        });
                        cx.notify();
                    }))
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::qr_modules;

    #[test]
    fn a_pairing_link_fits_a_qr_code_with_finder_patterns() {
        let url = "http://192.168.1.20:3774/pair#token=ABCDEFGH2345";
        let modules = qr_modules(url).expect("fits");
        assert!(modules.len() >= 21);
        assert!(modules.iter().all(|row| row.len() == modules.len()));
        // The three corner finder patterns start with a dark module.
        let last = modules.len() - 1;
        assert!(modules[0][0] && modules[0][last] && modules[last][0]);
    }
}
