# Central Policy: Execution Authority

## Authority separation

- Intelligence proposes.
- Execution refines.
- Risk constrains and authorizes.
- Chain workers execute only authorized plans.

## Rules

- No raw signal may reach a chain adapter without passing through risk and safety authorization.
- Authorization bounds (fee, slippage, leverage, notional limits) may be tightened downstream, never widened.
- Fail closed when required safety evidence is absent, stale, invalid, or contradictory.
