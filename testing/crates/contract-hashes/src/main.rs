//! Prints the hash lines of `docs/contracts.md`, one per contract, in the doc's order.

use std::io::Write;

fn main() -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for entry in lemnos_contract_hashes::entries() {
        writeln!(out, "{}\n", entry.line())?;
    }
    Ok(())
}
