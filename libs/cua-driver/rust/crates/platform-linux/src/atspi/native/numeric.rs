// SPDX-License-Identifier: MIT

//! The range of a slider or spin button.
use super::*;
use atspi::proxy::value::ValueProxy;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NumericControl {
    pub minimum: f64,
    pub maximum: f64,
}

pub(super) fn supported_role(role: &str) -> bool {
    matches!(role, "slider" | "spin button" | "spin box")
}

impl NumericControl {
    pub(super) fn valid(&self, current: f64) -> bool {
        self.minimum.is_finite()
            && self.maximum.is_finite()
            && current.is_finite()
            && self.minimum <= self.maximum
            && (self.minimum..=self.maximum).contains(&current)
    }
}

pub(super) async fn observe(value: &ValueProxy<'_>) -> Result<NumericControl> {
    let (minimum, maximum) = tokio::join!(call(value.minimum_value()), call(value.maximum_value()));
    let range = NumericControl {
        minimum: minimum.ok_or_else(|| anyhow!("numeric minimum timeout"))??,
        maximum: maximum.ok_or_else(|| anyhow!("numeric maximum timeout"))??,
    };
    Ok(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_finite_range_that_contains_the_value_is_reported() {
        let range = NumericControl {
            minimum: -10.,
            maximum: 20.,
        };
        for value in [-10., 4., 20.] {
            assert!(range.valid(value));
        }
        for value in [-11., 21., f64::NAN, f64::INFINITY] {
            assert!(!range.valid(value));
        }
        for bad in [
            NumericControl {
                minimum: 30.,
                ..range
            },
            NumericControl {
                minimum: f64::NEG_INFINITY,
                ..range
            },
            NumericControl {
                maximum: f64::NAN,
                ..range
            },
        ] {
            assert!(!bad.valid(4.));
        }
    }
}
