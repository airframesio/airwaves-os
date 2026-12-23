from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main, mock
import uuid

import broker
import json
import provision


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

    def test_authority(self):
        self.ticket()
        with mock.patch.object(broker, "headscale", return_value=[
                {"id": 1, "user": {"id": 1}}, {"id": 12, "user": {"id": 2}}]) as hs:
            for number in ["1", "23", "-1"]:
                with self.assertRaises(ValueError):
                    broker.issue(dict(action="revoke", primary="p", node=number), True, 2)
            broker.issue(dict(action="revoke", primary="p", node="12"), True, 3)
            hs.assert_called_with("nodes", "delete", "--force", "--identifier", "12")

    def test_failed_issuance_can_retry(self):
        broker.receipt.unlink()
        with mock.patch.object(broker, "key", side_effect=OSError()):
            with self.assertRaises(OSError):
                broker.issue(dict(action="primary"), True, 1)
        broker.issue(dict(action="primary"), True, 2)
        ticket = self.ticket()
        with mock.patch.object(broker, "key", side_effect=OSError()):
            with self.assertRaises(OSError):
                broker.issue(ticket, False, 3)
        self.assertEqual(broker.issue(ticket, False, 4)["key"], "key2")

    def test_roles(self):
        for action in ["primary", "invite", "revoke"]:
            with self.assertRaises(ValueError):
                broker.issue(dict(action=action), False, 0)
        with self.assertRaises(FileExistsError):
            broker.issue(dict(action="primary"), True, 5)
        self.ticket()
        with self.assertRaises(ValueError):
            broker.issue(dict(self.invite, primary="other"), True, 6)


class Credentials(TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "fleet"
        provision.update(self.root, "init", "base", "https://broker.test", "https://coord.test")
        patch = mock.patch.object(broker, "ROOT", self.root / "pilot")
        patch.start()
        self.addCleanup(patch.stop)

    def device(self, name):
        path = self.root / "devices" / name / "fleet.json"
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        return json.loads(path.read_text())

    def test_separate_credentials(self):
        provision.update(self.root, "add", "east")
        provision.update(self.root, "add", "west")
        base, east, west = [self.device(name) for name in ("base", "east", "west")]
        registry = (broker.ROOT / "credentials.json").read_text()
        for field in ("approval", "token"):
            self.assertEqual(len({d[field] for d in (base, east, west)}), 3)
            for device in (base, east, west):
                self.assertNotIn(device[field], registry)
        self.assertTrue(broker.authorize("Bearer " + base["token"]))
        self.assertFalse(broker.authorize("Bearer " + east["token"]))
        provision.update(self.root, "disable", "east")
        with self.assertRaises(ValueError):
            broker.authorize("Bearer " + east["token"])
        self.assertFalse(broker.authorize("Bearer " + west["token"]))
        self.assertTrue(broker.authorize("Bearer " + base["token"]))

    def test_invalid_operations_leave_owner_intact(self):
        before = self.device("base")
        for op, name in [("add", "../x"), ("disable", "base"), ("add", "base")]:
            with self.assertRaises(ValueError):
                provision.update(self.root, op, name)
        self.assertEqual(before, self.device("base"))
        for origin in ["http://example.org", "https://a@b", "https://a/path", "https://a:99999"]:
            with self.assertRaises(ValueError):
                provision.origin(origin)

    def test_no_shared_fallback(self):
        old = "a" * 64
        (broker.ROOT / "receiver").write_text(old)
        with self.assertRaises(ValueError):
            broker.authorize("Bearer " + old)
        (broker.ROOT / "credentials.json").write_text("{}")
        with self.assertRaises(ValueError):
            broker.authorize("Bearer " + self.device("base")["token"])


if __name__ == "__main__":
    main()
