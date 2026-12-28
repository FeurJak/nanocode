use crate::{ClaudeModel, EstimatedUsdCost, ServiceTier, UsdAmount};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClaudeTokens {
    pub input_tokens: u64,

    pub cache_read_input_tokens: u64,

    pub cache_write_5m_input_tokens: u64,

    pub cache_write_1h_input_tokens: u64,

    pub output_tokens: u64,
}

impl ClaudeTokens {
    #[must_use]
    pub const fn prompt_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.cache_write_5m_input_tokens)
            .saturating_add(self.cache_write_1h_input_tokens)
    }
}

#[derive(Clone, Copy)]
struct Rates {
    input: u64,
    output: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
}

const fn rates(
    input: u64,
    output: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
) -> Rates {
    Rates {
        input,
        output,
        cache_write_5m,
        cache_write_1h,
        cache_read,
    }
}

const HAIKU_55_STANDARD_PROMPT_TOKENS: u64 = 100_000;
const REGIONAL_PERCENT: u64 = 110;
const PERCENT: u64 = 100;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InferenceRoute {
    #[default]
    Global,
    Regional,
}

impl InferenceRoute {
    const fn scale(self, amount: UsdAmount) -> UsdAmount {
        match self {
            Self::Global => amount,
            Self::Regional => UsdAmount::from_nano_usd(
                amount.nano_usd().saturating_mul(REGIONAL_PERCENT) / PERCENT,
            ),
        }
    }
}

impl ClaudeModel {
    #[must_use]
    pub fn estimate_cost(self, tokens: ClaudeTokens, fast_mode: bool) -> Option<EstimatedUsdCost> {
        self.estimate_cost_on(tokens, fast_mode, InferenceRoute::Global)
    }

    #[must_use]
    pub fn estimate_cost_on(
        self,
        tokens: ClaudeTokens,
        fast_mode: bool,
        route: InferenceRoute,
    ) -> Option<EstimatedUsdCost> {
        let rates = self.rates(tokens.prompt_tokens(), fast_mode)?;
        let cache_write =
            UsdAmount::saturating_mul(tokens.cache_write_5m_input_tokens, rates.cache_write_5m)
                .saturating_add(UsdAmount::saturating_mul(
                    tokens.cache_write_1h_input_tokens,
                    rates.cache_write_1h,
                ));
        Some(EstimatedUsdCost::new(
            route.scale(UsdAmount::saturating_mul(tokens.input_tokens, rates.input)),
            route.scale(UsdAmount::saturating_mul(
                tokens.cache_read_input_tokens,
                rates.cache_read,
            )),
            route.scale(cache_write),
            route.scale(UsdAmount::saturating_mul(
                tokens.output_tokens,
                rates.output,
            )),
            ServiceTier::from_fast_mode(fast_mode),
        ))
    }

    #[must_use]
    pub const fn cache_refreshes(self, one_hour: bool, fast_mode: bool) -> Option<u64> {
        match self.rates(0, fast_mode) {
            Some(rates) => {
                let write = if one_hour {
                    rates.cache_write_1h
                } else {
                    rates.cache_write_5m
                };
                write.checked_div(rates.cache_read)
            }
            None => None,
        }
    }

    const fn rates(self, prompt_tokens: u64, fast_mode: bool) -> Option<Rates> {
        Some(match (self, fast_mode) {
            (Self::Fable55 | Self::Fable51 | Self::Mythos51, false) => {
                rates(10_000, 50_000, 12_500, 20_000, 250)
            }
            (Self::Fable52 | Self::Mythos52, false) => rates(8_000, 40_000, 10_000, 16_000, 200),
            (Self::Fable52 | Self::Mythos52, true) => rates(16_000, 80_000, 20_000, 32_000, 400),
            (Self::Opus55, false) => rates(4_000, 20_000, 5_000, 8_000, 200),
            (Self::Opus55, true) => rates(8_000, 40_000, 10_000, 16_000, 400),
            (Self::Sonnet55, false) => rates(2_000, 10_000, 2_500, 4_000, 100),
            (Self::Haiku55, false) if prompt_tokens > HAIKU_55_STANDARD_PROMPT_TOKENS => {
                rates(500, 2_500, 625, 1_000, 50)
            }
            (Self::Haiku55, false) => rates(100, 500, 125, 200, 10),
            (Self::Opus46, false) => rates(5_000, 25_000, 6_250, 10_000, 500),
            (Self::Sonnet46, false) => rates(3_000, 15_000, 3_750, 6_000, 300),
            (Self::Haiku45, false) => rates(1_000, 5_000, 1_250, 2_000, 100),
            (_, true) => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Opus 5.6 is priced as Opus 5.5 (Anthropic's model page, 28 Dec): input 4, output 20, cache
    // write 5 (5 minutes) and 8 (1 hour), cache read 0.20 per million tokens; fast mode 2x each.
    #[test]
    fn opus_5_6_is_priced_as_opus_5_5_in_both_modes() {
        let tokens = ClaudeTokens {
            input_tokens: 1_000_000,
            cache_read_input_tokens: 2_000_000,
            cache_write_5m_input_tokens: 3_000_000,
            cache_write_1h_input_tokens: 4_000_000,
            output_tokens: 5_000_000,
        };
        for fast in [false, true] {
            let five = ClaudeModel::Opus55.estimate_cost(tokens, fast);
            let six = ClaudeModel::Opus56.estimate_cost(tokens, fast);
            assert!(six.is_some(), "Opus 5.6 has a price (fast {fast})");
            assert_eq!(six, five, "fast {fast}");
        }
        assert_eq!(ClaudeModel::Opus56.cache_refreshes(true, false), ClaudeModel::Opus55.cache_refreshes(true, false));
    }
}
