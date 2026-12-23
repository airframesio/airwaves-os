from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main, mock
import uuid

import broker


class Pair(TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        broker.receipt = Path(directory.name) / 'issued'
        broker.pending.clear()
        self.invite = dict(action="invite", primary="p", nonce=str(uuid.uuid4()))
        patch = mock.patch.object(broker, "key", side_effect=lambda user: f"key{user}")
        patch.start()
        self.addCleanup(patch.stop)
        broker.issue(dict(action="primary"), True, 0)

    def ticket(self):
        return dict(action="join", **broker.issue(self.invite, True, 0))

    def test_one_use(self):
        first = self.ticket()
        second = self.ticket()
        with self.assertRaises(KeyError):
            broker.issue(first, False, 1)
        self.assertEqual(broker.issue(second, False, 2),
                         dict(primary="p", key="key2", nonce=self.invite["nonce"]))
        with self.assertRaises(KeyError):
            broker.issue(second, False, 3)

    def test_expiry(self):
        with self.assertRaises(KeyError):
            broker.issue(self.ticket(), False, 300)

    def test_roles(self):
        for action in ["primary", "invite", "revoke"]:
            with self.assertRaises(ValueError):
                broker.issue(dict(action=action), False, 0)
        with self.assertRaises(FileExistsError):
            broker.issue(dict(action="primary"), True, 5)
        self.ticket()
        with self.assertRaises(ValueError):
            broker.issue(dict(self.invite, primary="other"), True, 6)


if __name__ == "__main__":
    main()
