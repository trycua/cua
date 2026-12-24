// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exact, product-specific anchors for approved existing-profile setup.

use std::time::Duration;

use super::{BrowserProduct, BrowserRefusal, BrowserRefusalCode};

/// Cold browser profiles can spend several seconds initializing their internal
/// DevTools page. Keep one bounded timeout across platform adapters so a slow
/// first render does not become platform-specific behavior.
pub const EXISTING_PROFILE_SETUP_READY_TIMEOUT: Duration = Duration::from_secs(12);

/// Accessibility-visible anchors for a Chromium product's internal remote
/// debugging page. Adapters still require an exact native window and exact
/// control matches; these values only describe the product surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserSetupDescriptor {
    pub product: BrowserProduct,
    pub product_name: &'static str,
    pub setup_url: &'static str,
    /// The URI the rendered setup page reports as its document. Brave serves
    /// `brave://` pages under the `chrome://` scheme, so it differs from
    /// `setup_url` there.
    pub document_url: &'static str,
    pub page_titles: &'static [&'static str],
    pub page_heading: &'static str,
    pub checkbox_label: &'static str,
    pub tab_close_labels: &'static [&'static str],
}

impl BrowserSetupDescriptor {
    pub fn setup_not_ready(&self) -> BrowserRefusal {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            format!(
                "the exact {} remote-debugging setup page did not become ready. Check {} in the approved window.",
                self.product_name, self.setup_url,
            ),
        )
    }
}

const CHROME_TITLES: &[&str] = &["Inspect with Chrome Developer Tools"];
const CHROMIUM_TITLES: &[&str] = &[
    "Inspect with Chromium Developer Tools",
    "Inspect with Chrome Developer Tools",
];
const EDGE_TITLES: &[&str] = &[
    "Inspect with Edge Developer Tools",
    "Inspect with Microsoft Edge DevTools",
    "Inspect with Edge DevTools",
];
const BRAVE_TITLES: &[&str] = &[
    "Inspect with Chrome Developer Tools",
    "Inspect with Brave Developer Tools",
];
const CHROME_TAB_CLOSE_LABELS: &[&str] = &["Close"];
const EDGE_TAB_CLOSE_LABELS: &[&str] = &["Close tab"];
const BRAVE_TAB_CLOSE_LABELS: &[&str] = &["Close", "Close tab"];

const CHROME: BrowserSetupDescriptor = BrowserSetupDescriptor {
    product: BrowserProduct::GoogleChrome,
    product_name: "Google Chrome",
    setup_url: "chrome://inspect/#remote-debugging",
    document_url: "chrome://inspect/#remote-debugging",
    page_titles: CHROME_TITLES,
    page_heading: "Remote debugging",
    checkbox_label: "Allow remote debugging for this browser instance",
    tab_close_labels: CHROME_TAB_CLOSE_LABELS,
};

const CHROMIUM: BrowserSetupDescriptor = BrowserSetupDescriptor {
    product: BrowserProduct::Chromium,
    product_name: "Chromium",
    setup_url: "chrome://inspect/#remote-debugging",
    document_url: "chrome://inspect/#remote-debugging",
    page_titles: CHROMIUM_TITLES,
    page_heading: "Remote debugging",
    checkbox_label: "Allow remote debugging for this browser instance",
    tab_close_labels: CHROME_TAB_CLOSE_LABELS,
};

const EDGE: BrowserSetupDescriptor = BrowserSetupDescriptor {
    product: BrowserProduct::MicrosoftEdge,
    product_name: "Microsoft Edge",
    setup_url: "edge://inspect/#remote-debugging",
    document_url: "edge://inspect/#remote-debugging",
    page_titles: EDGE_TITLES,
    page_heading: "Remote debugging",
    checkbox_label: "Allow remote debugging for this browser instance",
    tab_close_labels: EDGE_TAB_CLOSE_LABELS,
};

const BRAVE: BrowserSetupDescriptor = BrowserSetupDescriptor {
    product: BrowserProduct::Brave,
    product_name: "Brave",
    setup_url: "brave://inspect/#remote-debugging",
    document_url: "chrome://inspect/#remote-debugging",
    page_titles: BRAVE_TITLES,
    page_heading: "Remote debugging",
    checkbox_label: "Allow remote debugging for this browser instance",
    tab_close_labels: BRAVE_TAB_CLOSE_LABELS,
};

// Dia has no accessible tab strip or omnibox; its macOS adapter opens, proves
// and closes the tab through Dia's AppleScript instead. Arc shares the same
// shell but has no Chromium browser window to host the connection prompt, so
// Chromium denies every connection and Arc gets no descriptor.
const DIA: BrowserSetupDescriptor = BrowserSetupDescriptor {
    product: BrowserProduct::Dia,
    product_name: "Dia",
    setup_url: "dia://inspect/#remote-debugging",
    // Only the Linux AT-SPI proof reads this, and Dia ships only on macOS.
    document_url: "chrome://inspect/#remote-debugging",
    page_titles: CHROME_TITLES,
    page_heading: "Remote debugging",
    checkbox_label: "Allow remote debugging for this browser instance",
    tab_close_labels: &[],
};

pub fn existing_profile_setup_descriptor(
    product: BrowserProduct,
) -> Option<&'static BrowserSetupDescriptor> {
    match product {
        BrowserProduct::GoogleChrome => Some(&CHROME),
        BrowserProduct::Chromium => Some(&CHROMIUM),
        BrowserProduct::MicrosoftEdge => Some(&EDGE),
        BrowserProduct::Brave => Some(&BRAVE),
        BrowserProduct::Dia => Some(&DIA),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_is_limited_to_products_with_exact_descriptors() {
        for product in [
            BrowserProduct::GoogleChrome,
            BrowserProduct::Chromium,
            BrowserProduct::MicrosoftEdge,
            BrowserProduct::Brave,
            BrowserProduct::Dia,
        ] {
            assert_eq!(
                existing_profile_setup_descriptor(product).unwrap().product,
                product
            );
        }
        let dia = existing_profile_setup_descriptor(BrowserProduct::Dia).unwrap();
        assert_eq!(dia.setup_url, "dia://inspect/#remote-debugging");
        assert_eq!(dia.page_titles, ["Inspect with Chrome Developer Tools"]);
        assert_eq!(dia.page_heading, "Remote debugging");
        assert_eq!(
            dia.checkbox_label,
            "Allow remote debugging for this browser instance"
        );
        for product in [
            BrowserProduct::Helium,
            BrowserProduct::Arc,
            BrowserProduct::Firefox,
            BrowserProduct::Safari,
            BrowserProduct::Electron,
            BrowserProduct::Other,
        ] {
            assert!(existing_profile_setup_descriptor(product).is_none());
        }
    }
}
