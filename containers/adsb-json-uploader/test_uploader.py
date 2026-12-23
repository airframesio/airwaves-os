"""Offline tests. Real sockets are forbidden for the whole suite."""

import base64
import contextlib
import gzip
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import call, patch

import uploader as u

NOW = 1800000000
FW = b"fwf_fake_test_only_not_real"
VOYDAR = b"sbk_" + b"ab" * 24
ROW = {
    "hex": "a0b1c2", "type": "adsb_icao", "lat": 49, "lon": -123,
    "seen": 0.1, "seen_pos": 0.2, "mlat": [], "tisb": [],
    "flight": "TEST42  ", "alt_baro": 28500, "gs": 325, "track": 60,
}
TOTAL = {"start": NOW - 100, "end": NOW - 5, "local": {"accepted": [200, 1]}}


class UploaderTest(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch("socket.create_connection", side_effect=AssertionError("network forbidden")))
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(u, "SOURCE", self.dir))
        self.enterContext(patch.object(u, "SECRETS", self.dir))
        self.log = self.enterContext(contextlib.redirect_stderr(io.StringIO()))
        self.enterContext(contextlib.redirect_stdout(self.log))
        self.enterContext(patch.object(u.time, "time", return_value=NOW))
        self.source()
        for network, key in (("flightwatch", FW), ("voydar", VOYDAR)):
            path = self.dir / network
            path.write_bytes(key + b"\n")
            path.chmod(0o400)

    def source(self, rows=None, stamp=NOW, total=TOTAL):
        data = {"now": stamp, "messages": 201, "aircraft": [ROW] if rows is None else rows, "station": "private"}
        (self.dir / "aircraft.json").write_text(json.dumps(data))
        (self.dir / "stats.json").write_text(json.dumps({"total": total}))

    def tearDown(self):
        for sensitive in (FW, VOYDAR, base64.b64encode(b"voydar:" + VOYDAR)):
            self.assertNotIn(sensitive.decode(), self.log.getvalue())

    def test_requires_one_explicit_local_destination(self):
        with patch.object(u, "run") as run:
            for args in ([], ["--share-with", "voydar"], ["--local-sdr-only", "--share-with", FW.decode()],
                         ["--local-sdr-only", "--share-with", "flightwatch", "voydar"]):
                self.assertEqual(u.main(args), 2)
            run.assert_not_called()
            u.main(["--local-sdr-only", "--share-with", "voydar"])
            run.assert_called_once_with("voydar")

    def test_public_malformed_missing_and_symlinked_keys_stop_before_upload(self):
        path = self.dir / "flightwatch"
        with patch.object(u, "post") as post, patch.dict("os.environ", {"FW_TOKEN": FW.decode()}):
            path.chmod(0o644)
            self.assertEqual(u.run("flightwatch"), 2)
            path.chmod(0o600)
            for value in (b"", b"fwf_short", VOYDAR, FW + b"\r\nx: y", b"fwf_" + b"x" * 300):
                path.write_bytes(value)
                self.assertEqual(u.run("flightwatch"), 2)
            path.rename(self.dir / "other")
            self.assertEqual(u.run("flightwatch"), 2)
            path.symlink_to(self.dir / "other")
            self.assertEqual(u.run("flightwatch"), 2)
            post.assert_not_called()

    def test_only_fresh_direct_observations_and_allowlisted_fields(self):
        skipped = [
            dict(ROW, type="mlat"), dict(ROW, type="adsr_icao"), dict(ROW, type="tisb_icao"),
            dict(ROW, mlat=["alt_baro"]), dict(ROW, tisb=["lat"]), dict(ROW, hex="~abc123"),
            dict(ROW, rId="remote"), dict(ROW, remote=True), dict(ROW, seen_pos=60),
            dict(ROW, lat=91), dict(ROW, seen=True), dict(ROW, lon=float("nan")),
            {k: v for k, v in ROW.items() if k != "mlat"}, None,
        ]
        self.source(skipped)
        self.assertIsNone(u.snapshot(NOW)[1])
        self.source(skipped + [dict(ROW, receiver="private", owner="private", squawk="ABCD")])
        stamp, body = u.snapshot(NOW)
        self.assertEqual(stamp, NOW)
        self.assertEqual(json.loads(gzip.decompress(body)), {"now": NOW, "messages": 201, "aircraft": [ROW]})

    def test_stale_mixed_or_network_only_decoder_cannot_upload(self):
        for total in (dict(TOTAL, remote={"accepted": [0]}), dict(TOTAL, remote=None),
                      dict(TOTAL, local={"accepted": [0]}), dict(TOTAL, local={}),
                      dict(TOTAL, end=NOW - 100), dict(TOTAL, start=NOW + 100), {}):
            self.source(total=total)
            with self.assertRaises(ValueError):
                u.snapshot(NOW)
        for stamp in (NOW + 20, NOW - 20):
            self.source(stamp=stamp)
            with self.assertRaises(ValueError):
                u.snapshot(NOW)

    def test_reject_duplicate_keys_and_symlinks(self):
        path = self.dir / "aircraft.json"
        path.write_text('{"type":"mlat","type":"adsb_icao"}')
        with self.assertRaises(ValueError):
            u.snapshot(NOW)
        path.unlink()
        path.symlink_to(self.dir / "stats.json")
        with self.assertRaises(OSError):
            u.snapshot(NOW)

    def test_fixed_https_contracts_and_no_redirects(self):
        for network, host, path, auth, media in (
            ("flightwatch", "getflightwatch.com", "/api/feed", "Bearer " + FW.decode(), "application/gzip"),
            ("voydar", "receiver.voydar.com", "/v1/beacon/adsb",
             "Basic " + base64.b64encode(b"voydar:" + VOYDAR).decode(), "application/json"),
        ):
            with patch.object(u.http.client, "HTTPSConnection") as connect:
                conn = connect.return_value
                response = conn.getresponse.return_value.__enter__.return_value
                response.status = 307
                self.assertEqual(u.run(network), 1)
                connect.assert_called_once_with(host, timeout=20)
                conn.request.assert_called_once()
                method, target, body, headers = conn.request.call_args.args
                self.assertEqual((method, target), ("POST", path))
                self.assertEqual(headers["Authorization"], auth)
                self.assertEqual(headers["Content-Type"], media)
                self.assertEqual(headers.get("Content-Encoding"), "gzip" if network == "voydar" else None)
                self.assertEqual(json.loads(gzip.decompress(body))["aircraft"], [ROW])
                conn.close.assert_called_once()

    def test_failure_backoff_recovery_and_auth_stop(self):
        results = [TimeoutError(FW.decode()), (503, None), (429, "80"), (202, None),
                   u.http.client.BadStatusLine(VOYDAR.decode()), (401, None)]
        with patch.object(u, "post", side_effect=results), patch.object(u.time, "sleep") as sleep, \
                patch.object(u, "snapshot", side_effect=[(x, b"data") for x in range(1, 7)]):
            self.assertEqual(u.run("voydar"), 1)
            self.assertEqual(sleep.call_args_list, [call(10), call(20), call(80), call(5), call(10)])
        self.assertEqual(u.retry_delay(1000, "invalid"), 300)
        self.assertEqual(u.retry_delay(1, "Fri, 15 Jan 2027 08:01:00 GMT"), 60)

    def test_never_replays_a_failed_snapshot(self):
        with patch.object(u, "snapshot", side_effect=[ValueError(), (1, None), (2, b"a"), (2, b"a"), (3, b"b")]), \
                patch.object(u, "post", side_effect=[(500, None), (403, None)]) as post, \
                patch.object(u.time, "sleep") as sleep:
            self.assertEqual(u.run("flightwatch"), 1)
            self.assertEqual(post.call_args_list, [call("flightwatch", FW, b"a"), call("flightwatch", FW, b"b")])
            self.assertEqual(sleep.call_args_list, [call(15), call(5), call(10), call(5)])


if __name__ == "__main__":
    unittest.main()
