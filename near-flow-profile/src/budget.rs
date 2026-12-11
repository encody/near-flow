// A flow's budget breakdown, as near-flow records it in native builds and
// `cargo near-flow budget` reads it: `near-flow` embeds this file through
// `near_flow_macros::budget_format!()`. Keep it free of dependencies but
// serde, and of paths outside it.

/// Set to a file's path, every flow entry run natively appends its
/// [`Budget`] to it, as a line of JSON.
pub const OUT_ENV: &str = "NEAR_FLOW_BUDGET";

/// A flow's budget as one entry planned it.
#[derive(Clone, Debug, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]
pub struct Budget {
    /// The contract's package.
    pub package: String,
    pub flow: String,
    /// The prepaid gas the flow needs: the sum of [`Budget::lines`] at
    /// depth 0, or its `min_prepaid_gas` if that is more.
    pub total: u64,
    /// The terms, in order; each line's terms follow it, one level deeper.
    pub lines: Vec<Line>,
}

/// One term of a [`Budget`], in gas.
#[derive(Clone, Debug, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]
pub struct Line {
    pub depth: usize,
    pub label: String,
    pub gas: u64,
}

impl ::std::fmt::Display for Budget {
    fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
        writeln!(
            f,
            "flow `{}` ({}): {} of prepaid gas",
            self.flow,
            self.package,
            tgas_thousandths(self.total)
        )?;
        let width = self.lines.iter().map(|l| 2 * l.depth + l.label.chars().count()).max().unwrap_or(0);
        for l in &self.lines {
            let indent = "  ".repeat(l.depth + 1);
            let pad = width - 2 * l.depth;
            writeln!(f, "{indent}{:<pad$}  {:>12}", l.label, tgas_thousandths(l.gas))?;
        }
        Ok(())
    }
}

/// `gas` in Tgas, to the thousandth, as a breakdown shows it: its smallest
/// terms are a few hundredths.
pub fn tgas_thousandths(gas: u64) -> String {
    // A thousandth of a Tgas is 10^9 gas.
    let thousandths = gas.saturating_add(500_000_000) / 1_000_000_000;
    format!("{}.{:03} Tgas", thousandths / 1000, thousandths % 1000)
}
