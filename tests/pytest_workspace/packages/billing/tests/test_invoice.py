import unittest

from billing.invoice import invoice_number, invoice_total


class InvoiceTests(unittest.TestCase):
    def test_total(self):
        self.assertEqual(invoice_total(100), 125)

    def test_number(self):
        self.assertEqual(invoice_number(7), "INV-00007")


class TestInherited(InvoiceTests):
    pass
