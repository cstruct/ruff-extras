RATES = {"standard": 0.25, "reduced": 0.12}


def tax(amount, rate="standard"):
    return amount * RATES[rate]


def apply_discount(amount, percent):
    return amount * (100 - percent) / 100


def round_price(amount):
    return round(amount, 2)
