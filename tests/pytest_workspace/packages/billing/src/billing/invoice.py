from shop.pricing import tax


def invoice_total(amount):
    return amount + tax(amount)


def invoice_number(sequence):
    return f"INV-{sequence:05}"
