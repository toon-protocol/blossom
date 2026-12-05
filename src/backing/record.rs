//! A holding record as bytes: what the canister keeps for each holding, opaque to it. The blob app
//! alone writes and reads these bytes. The first byte is the version, so a later layout can be
//! told from this one.
//!
//! Version 1, every integer big-endian, every text a `u16` length then UTF-8 bytes:
//! owner, expires at (`u64`), size (`u64`), content type, uploaded (`u64`), payer, amount
//! (`u128`), chain.

use super::{BackingError, HoldingRecord};
use crate::payment::Payment;

const VERSION: u8 = 1;

/// The most bytes the canister keeps for one record.
pub const MAX_RECORD_LEN: usize = 64 * 1024;

/// # Errors
/// Fails when a text is too long for its length prefix or the record for the canister's limit.
pub fn encode(record: &HoldingRecord) -> Result<Vec<u8>, BackingError> {
    let mut out = vec![VERSION];
    put_text(&mut out, &record.owner)?;
    out.extend_from_slice(&record.expires_at.to_be_bytes());
    out.extend_from_slice(&record.size.to_be_bytes());
    put_text(&mut out, &record.content_type)?;
    out.extend_from_slice(&record.uploaded.to_be_bytes());
    put_text(&mut out, record.payment.payer())?;
    out.extend_from_slice(&record.payment.amount().to_be_bytes());
    put_text(&mut out, record.payment.chain())?;
    if out.len() > MAX_RECORD_LEN {
        return Err(failed(format!(
            "a holding record of {} bytes is over the {MAX_RECORD_LEN} byte limit",
            out.len()
        )));
    }
    Ok(out)
}

/// # Errors
/// Fails on an unknown version or bytes that are not a whole record.
pub fn decode(bytes: &[u8]) -> Result<HoldingRecord, BackingError> {
    let mut r = Reader(bytes);
    let version = r.take::<1>()?[0];
    if version != VERSION {
        return Err(failed(format!("unknown holding record version {version}")));
    }
    let record = HoldingRecord {
        owner: r.text()?,
        expires_at: u64::from_be_bytes(r.take()?),
        size: u64::from_be_bytes(r.take()?),
        content_type: r.text()?,
        uploaded: u64::from_be_bytes(r.take()?),
        payment: Payment::new(r.text()?, u128::from_be_bytes(r.take()?), r.text()?),
    };
    if !r.0.is_empty() {
        return Err(failed("a holding record has bytes left over".into()));
    }
    Ok(record)
}

fn failed(message: String) -> BackingError {
    BackingError::Failed(message.into())
}

fn put_text(out: &mut Vec<u8>, text: &str) -> Result<(), BackingError> {
    let len = u16::try_from(text.len()).map_err(|_| {
        failed(format!(
            "a {} byte text is too long for a holding record",
            text.len()
        ))
    })?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], BackingError> {
        let Some((head, rest)) = self.0.split_first_chunk::<N>() else {
            return Err(failed("a holding record ends early".into()));
        };
        self.0 = rest;
        Ok(*head)
    }

    fn text(&mut self) -> Result<String, BackingError> {
        let len = usize::from(u16::from_be_bytes(self.take()?));
        if self.0.len() < len {
            return Err(failed("a holding record ends early".into()));
        }
        let (text, rest) = self.0.split_at(len);
        self.0 = rest;
        String::from_utf8(text.to_vec()).map_err(|e| BackingError::Failed(Box::new(e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> HoldingRecord {
        HoldingRecord {
            owner: "ab".repeat(32),
            expires_at: 1_700_000_000,
            size: 1_992_294,
            content_type: "image/png".into(),
            uploaded: 1_699_000_000,
            payment: Payment::new("0xchannelkey".into(), 1010, "evm:31337".into()),
        }
    }

    #[test]
    fn a_record_reads_back_as_it_was_written() {
        let bytes = encode(&record()).unwrap();
        assert_eq!(bytes[0], 1);
        assert_eq!(decode(&bytes).unwrap(), record());
    }

    #[test]
    fn a_record_of_another_version_or_cut_short_is_refused() {
        let mut bytes = encode(&record()).unwrap();
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        bytes[0] = 2;
        assert!(decode(&bytes).is_err());
    }
}
