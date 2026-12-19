"""A real official SDK client against a separate server process. Synthetic logs only."""
import asyncio
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

SERVER = Path(__file__).with_name("server.py").resolve()


class WireTests(unittest.TestCase):
    def test_stdio(self):
        with tempfile.TemporaryDirectory() as work:
            asyncio.run(asyncio.wait_for(self.check(Path(work)), timeout=30))

    @unittest.skipUnless(os.environ.get("WINEGLASS_TEST_RUNTIME"), "set WINEGLASS_TEST_RUNTIME to a trusted local Wineglass executable")
    def test_opt_in_playtest(self):
        with tempfile.TemporaryDirectory() as work:
            asyncio.run(asyncio.wait_for(self.check_playtest(Path(work)), timeout=35))

    async def check_playtest(self, root):
        params = StdioServerParameters(
            command=sys.executable, args=["-B", str(SERVER), "--log-dir", str(root),
                                          "--smoke-runtime", os.environ["WINEGLASS_TEST_RUNTIME"]]
        )
        async with stdio_client(params) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                available = {t.name for t in (await session.list_tools()).tools}
                self.assertEqual(available, {"latest_launch", "recent_failures", "list_playtests", "run_playtest"})
                listed = await session.call_tool("list_playtests", {})
                self.assertFalse(listed.isError)
                listed_data = listed.structuredContent or json.loads(listed.content[0].text)
                self.assertEqual([t["test_id"] for t in listed_data["playtests"]], ["hello-headless"])
                invalid = await session.call_tool("run_playtest", {"test_id": "unregistered"})
                self.assertTrue(invalid.isError)
                ran = await session.call_tool("run_playtest", {"test_id": "hello-headless"})
                self.assertFalse(ran.isError)
                self.assertEqual(ran.structuredContent or json.loads(ran.content[0].text),
                                 {"test_id": "hello-headless", "status": "passed"})

    def test_troubleshooting_prompt(self):
        with tempfile.TemporaryDirectory() as work:
            asyncio.run(asyncio.wait_for(self.check_troubleshooting_prompt(Path(work)), timeout=30))

    async def check_troubleshooting_prompt(self, root):
        # Retrieval must work without any launch data or opt-in test runtime.
        params = StdioServerParameters(
            command=sys.executable, args=["-B", str(SERVER), "--log-dir", str(root)]
        )
        async with stdio_client(params) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                found = (await session.list_prompts()).prompts
                self.assertIn("diagnose_wineglass_crash", [prompt.name for prompt in found])
                prompt = next(item for item in found if item.name == "diagnose_wineglass_crash")
                self.assertFalse(prompt.arguments)
                guide = await session.get_prompt(prompt.name)
                expected = (SERVER.parent / "skills" / "diagnose-wineglass-crash" / "SKILL.md").read_text(
                    encoding="utf-8"
                )
                self.assertEqual(len(guide.messages), 1)
                self.assertEqual(guide.messages[0].content.type, "text")
                self.assertEqual(guide.messages[0].content.text, expected)
                self.assertNotIn(str(root), guide.model_dump_json())

    async def check(self, root):
        private = "PRIVATE_PAYLOAD_do_not_copy"
        (root / "launch-1760000000000-1.log").write_text(
            "Wineglass 0.1.0 linux x86_64 build_id=fixture-1\n"
            f"[compatibility] launch blocker: unsupported AArch64 instruction {private}\n"
            "Worker exit status: 1\n", encoding="ascii",
        )
        params = StdioServerParameters(
            command=sys.executable, args=["-B", str(SERVER), "--log-dir", str(root)]
        )
        async with stdio_client(params) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                tools = (await session.list_tools()).tools
                self.assertEqual({t.name for t in tools}, {"latest_launch", "recent_failures"})
                for tool in tools:
                    self.assertTrue(tool.annotations.readOnlyHint)
                    self.assertFalse(tool.annotations.openWorldHint)
                    self.assertNotIn("path", tool.inputSchema.get("properties", {}))
                for tool_name, kwargs in [("latest_launch", {}), ("recent_failures", {"limit": 1})]:
                    result = await session.call_tool(tool_name, kwargs)
                    self.assertFalse(result.isError)
                    self.assertNotIn(private, result.model_dump_json())
                    self.assertNotIn(root.name, result.model_dump_json())
                    record = result.structuredContent["reports"][0]
                    self.assertEqual(record["category"], "unsupported_instruction")
                    self.assertEqual(record["runtime"]["build_id"], "fixture-1")
                    self.assertEqual(record["outcome"], "failed")
                    self.assertEqual(record["exit_code"], 1)
                bad = await session.call_tool("recent_failures", {"limit": 99})
                self.assertTrue(bad.isError)
                # A portable/install-only setup has no playback or execution capability.
                self.assertTrue((await session.call_tool("run_playtest", {"test_id": "hello-headless"})).isError)
                (root / "launch-1760000000001-4.log").write_text(
                    "Wineglass 0.1.0 linux aarch64 build_id=fixture-2\n"
                    "Worker exit status: 0\n", encoding="ascii",
                )
                latest = (await session.call_tool("latest_launch", {})).structuredContent
                self.assertEqual(latest["reports"][0]["outcome"], "clean_exit")
                failed = (await session.call_tool("recent_failures", {})).structuredContent
                self.assertEqual(len(failed["reports"]), 1)


if __name__ == "__main__":
    unittest.main()
