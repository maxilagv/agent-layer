# Private inventory evaluation fixture

React/TypeScript UI, FastAPI/Python service and SQLite persistence. The local
`company_stock` package is an unpublished dependency: read its implementation
and contract rather than assuming a similarly named public API.

The acceptance runner keeps its oracle outside the candidate workspace. It
creates deliberately defective starting copies for agent trials. The reference
implementation is used only to validate the evaluator, not to claim LLM quality.
