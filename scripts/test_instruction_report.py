import unittest
from instruction_report import CASES, collect


class ReportTests(unittest.TestCase):
    def cases(self, **counts):
        metrics = {"Ir": {"values": counts}}
        profile = {"tool": "Callgrind", "data": {"total": {"metrics": metrics}}}
        return [{"version": "7", "function_name": name, "id": case, "profiles": [profile]}
                for name, case in CASES]

    def test_measurement_and_comparison(self):
        self.assertEqual(len(collect(self.cases(new=91), False)), 5)
        self.assertEqual(len(collect(self.cases(new=91, old=100), True)), 5)

    def test_invalid_or_incomplete(self):
        rows = self.cases(new=91, old=100)
        for bad in [rows[:-1], rows + rows, self.cases(new=91),
                    self.cases(new=True, old=5), self.cases(new=91, old=0)]:
            with self.assertRaises(ValueError):
                collect(bad, True)


if __name__ == "__main__":
    unittest.main()
