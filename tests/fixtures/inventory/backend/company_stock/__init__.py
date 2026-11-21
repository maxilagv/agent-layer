"""Private contract: quantities are positive integers, keys are stable per request."""
def quantity(value: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise ValueError('quantity must be a positive integer')
    return value
