use crate::error::ApiError;

/// The connector's statement of what paid for a request (`X-TOON-Payer` / `-Amount` / `-Chain`).
///
/// It is recorded and trusted, never checked. The payer is not an identity: ownership comes from
/// the upload authorization's signer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payment {
    payer: String,
    amount: u128,
    chain: String,
}

impl Payment {
    /// The channel key that paid: never an identity.
    #[must_use]
    pub fn payer(&self) -> &str {
        &self.payer
    }

    /// The amount the connector states was paid.
    #[must_use]
    pub fn amount(&self) -> u128 {
        self.amount
    }

    /// The chain the payment settles on (for example `evm:31337`).
    #[must_use]
    pub fn chain(&self) -> &str {
        &self.chain
    }

    /// A statement made before and kept: read back from a holding record.
    #[must_use]
    pub(crate) fn new(payer: String, amount: u128, chain: String) -> Self {
        Self {
            payer,
            amount,
            chain,
        }
    }

    /// A statement for tests: what the connector would state for a small payment.
    #[cfg(test)]
    pub(crate) fn example() -> Self {
        Self::new("payer".into(), 1, "evm:31337".into())
    }

    /// A statement from its plain strings, as the connector states them.
    ///
    /// # Errors
    /// [`ApiError::PaymentStatement`] when a part is empty or (for the amount) not an unsigned
    /// integer.
    pub fn from_statement(payer: &str, amount: &str, chain: &str) -> Result<Self, ApiError> {
        let (payer, amount, chain) = (payer.trim(), amount.trim(), chain.trim());
        if payer.is_empty() || chain.is_empty() {
            return Err(ApiError::PaymentStatement);
        }
        Ok(Self {
            payer: payer.to_owned(),
            amount: amount.parse().map_err(|_| ApiError::PaymentStatement)?,
            chain: chain.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_full_statement() {
        let payment = Payment::from_statement("abc", "1010", "evm:31337").unwrap();
        assert_eq!(payment.amount, 1010);
        assert_eq!(payment.chain, "evm:31337");
    }

    #[test]
    fn refuses_a_partial_or_malformed_statement() {
        assert!(Payment::from_statement("", "1010", "c").is_err());
        assert!(Payment::from_statement("abc", "1010", " ").is_err());
        assert!(Payment::from_statement("abc", "-5", "c").is_err());
        assert!(Payment::from_statement("abc", "", "c").is_err());
    }
}
