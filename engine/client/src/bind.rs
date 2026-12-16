//! The bind check: what a typed client compares with a device before it calls anything. The
//! blocking client, the async client and the polled session all run this same check.
//!
//! The rule, for a contract `C` the client was built with:
//! 1. the device provides the contract's tag, or the open is refused;
//! 2. the device's base hash for it equals the client's base hash (`C::HASH`): the base methods
//!    are laid out the same, or the open is refused;
//! 3. each method the client has, base or added, is usable when the device has a method with the
//!    same number and name and the same method hash, and every added field the client's method
//!    carries (by the field's own hash). A method that is not is refused at its call, with the
//!    reason (a method missing, another shape, a field missing), and nothing is sent; the open
//!    goes ahead, and every usable method is called as usual. So a newer client works with an
//!    older device for everything both have.
//!
//! Extra methods and fields on the device are ignored.

use lemnos_core::{Contract, layout};

use crate::DeviceDescription;
use crate::error::Error;

/// The methods of `C` the device cannot serve as `C` has them, each with the error its call gets;
/// an error when the device cannot be opened for `C` at all.
pub(crate) fn verify<C: Contract + ?Sized>(
    description: &DeviceDescription,
) -> Result<Vec<(u16, Error)>, Error> {
    let contract = C::TAG.as_str();
    let Some(theirs) = description
        .contracts
        .iter()
        .find(|found| found.tag == contract)
    else {
        return Err(Error::ContractMissing {
            contract: contract.to_string(),
        });
    };
    if theirs.hash != C::HASH {
        return Err(Error::ContractMismatch {
            contract: contract.to_string(),
            ours: C::HASH,
            theirs: theirs.hash,
        });
    }
    let mut refused = Vec::new();
    for method in C::INFO.methods {
        let found = theirs
            .methods
            .iter()
            .find(|found| found.id == method.id && found.name == method.name);
        let Some(found) = found else {
            refused.push((
                method.id,
                Error::MethodMissing {
                    contract: contract.to_string(),
                    method: method.id,
                    name: method.name.to_string(),
                },
            ));
            continue;
        };
        if found.hash != layout::method_hash(method) {
            refused.push((
                method.id,
                Error::MethodShape {
                    contract: contract.to_string(),
                    method: method.id,
                    name: method.name.to_string(),
                },
            ));
            continue;
        }
        let mut missing = None;
        layout::added_fields(method, &mut |field, hash| {
            if missing.is_none() && !found.added_fields.contains(&hash) {
                missing = Some(field);
            }
        });
        if let Some(field) = missing {
            refused.push((
                method.id,
                Error::FieldMissing {
                    contract: contract.to_string(),
                    method: method.id,
                    name: method.name.to_string(),
                    field: field.to_string(),
                },
            ));
        }
    }
    Ok(refused)
}
