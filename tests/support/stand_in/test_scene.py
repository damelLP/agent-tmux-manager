"""Lifecycle scene mapping and explicitly synthetic editor/selection mutations."""
import unittest

import scene
from test_screens import catalog, assets


SPECS = catalog()
ASSETS = {path: text for spec in SPECS for path, text in assets(spec).items()}


def render(mode, frame, draft="", variant="u5", columns=120, rows=40, selection=1):
    return scene.render_state(SPECS, ASSETS, mode, frame, draft, variant, columns, rows, selection)


class SceneTests(unittest.TestCase):
    def test_all_runtime_frames_have_real_sources(self):
        common = ["fresh", "working", "idle", "clearing", "clear-complete", "interrupted"]
        extras = {"claude": ["permission", "denied", "folder-trust"],
                  "codex": ["permission", "folder-trust", "update", "hooks-review", "hooks-list", "worktree"],
                  "pi": []}
        for mode in extras:
            for frame in common + extras[mode]:
                with self.subTest(mode=mode, frame=frame):
                    result = render(mode, frame)
                    self.assertIn(result.source, ASSETS)
                    self.assertNotIn("stand-in", result.terminal)
        # Unknown states must not silently become fresh editors.
        with self.assertRaises(ValueError):
            render("pi", "invented")

    def test_drafts_render_on_every_lifecycle_frame_at_catalog_sizes(self):
        frames = ["fresh", "working", "idle", "clearing", "clear-complete", "interrupted"]
        sizes = {(s["columns"], s["rows"]) for s in SPECS}
        for mode in ["claude", "codex", "pi"]:
            for frame in frames:
                for columns, rows in sizes:
                    with self.subTest(mode=mode, frame=frame, size=(columns, rows)):
                        if mode == "pi" and columns < 86:
                            with self.assertRaisesRegex(ValueError, "requires at least 86x19"):
                                render(mode, frame, "busy draft", columns=columns, rows=rows)
                            continue
                        result = render(mode, frame, "busy draft", columns=columns, rows=rows)
                        text = "\n".join(result.lines)
                        if mode == "codex" and frame == "clearing":
                            self.assertEqual(text.strip(), "")
                        else:
                            self.assertIn("busy draft", text)

    def test_native_source_is_exact_even_when_model_has_diagnostic_detail(self):
        for mode, variant in [("claude", "rich-enabled"), ("codex", "rich")]:
            result = render(mode, "fresh", variant=variant, columns=100, rows=30)
            expected = ASSETS[result.source].partition("\n")[2]
            self.assertEqual("\n".join(result.lines) + "\n", expected)
            self.assertIsNotNone(result.styled_lines)

    def test_draft_replaces_only_active_slot_and_controls_are_visible(self):
        for mode, prefix in [("claude", "❯\u00a0"), ("codex", "› "), ("pi", "")]:
            result = render(mode, "idle", "new\x1b[2J\tλ\nnext")
            text = "\n".join(result.lines)
            self.assertIn(prefix + "new\\x1b[2J\\tλ", text)
            self.assertIn("next", text)
            self.assertNotIn("\x1b", text)
            self.assertNotIn("\t", text)
            self.assertEqual(len(result.lines), 40)

    def test_cleared_interrupt_draft_does_not_restore_fixture_prompt(self):
        result = render("claude", "interrupted", "")
        active = [line for line in result.lines if line.startswith("❯")][-1]
        self.assertEqual(active, "❯\u00a0")

    def test_value_variant_changes_only_scalars_and_never_user_draft(self):
        for mode, version, model in [("claude", "9.8.765", "Opus 9.99"),
                                     ("codex", "0.987.6", "GPT-9-Dawn"),
                                     ("pi", "9.8.7", "gpt-9-dawn")]:
            with self.subTest(mode=mode):
                fresh = render(mode, "fresh", variant="values")
                text = "\n".join(fresh.lines)
                self.assertIn(version, text)
                self.assertIn(model, text)
                self.assertEqual(fresh.source, render(mode, "fresh").source)
                draft = "Haiku 5.5 gpt-6-luna $0.000 1.5.0"
                self.assertIn(draft, "\n".join(render(mode, "idle", draft, variant="values").lines))
        self.assertIn("$0.000", "\n".join(render("pi", "fresh", variant="values").lines))
        self.assertIn("$4.321", "\n".join(render("pi", "idle", variant="values").lines))
        self.assertIn("✳ Generating…", "\n".join(render("claude", "working", variant="values").lines))
        self.assertIn("⠏ Working", "\n".join(render("pi", "working", variant="values").lines))

    def test_codex_value_variant_update_banner_offers_a_newer_version(self):
        import re
        for spec in SPECS:
            if spec["mode"] == "codex" and (spec["state"] == "update" or
                    spec["key"] in ("codex.idle.u5", "codex.clear-menu.u5")):
                with self.subTest(source=spec["source"]):
                    result = scene.render_state([spec], ASSETS, "codex", spec["state"], "",
                                                "values", 120, 40, 1)
                    text = "\n".join(result.lines)
                    match = re.search(r"(\d+\.\d+\.\d+) (?:→|->) (\d+\.\d+\.\d+)", text)
                    self.assertIsNotNone(match)
                    current, offered = match.groups()
                    self.assertGreater(tuple(map(int, offered.split("."))),
                                       tuple(map(int, current.split("."))))

    def test_pi_draft_keeps_current_session_history_and_footer(self):
        for frame in ["fresh", "clear-complete", "idle"]:
            original = render("pi", frame)
            drafted = render("pi", frame, "my draft")
            start, end, _ = scene.editor_slot(list(original.lines), "pi")
            self.assertEqual(drafted.source, original.source)
            self.assertEqual(drafted.lines[:start], original.lines[:start])
            self.assertEqual(drafted.lines[start:end], ("my draft",))
            self.assertEqual(drafted.lines[end:], original.lines[end:])
            self.assertEqual(render("pi", frame).lines, original.lines)

    def test_pi_runtime_moves_cursor_back_to_the_editor_after_paint(self):
        # Synthetic: cursor per stock pi 1.5.2 renderer on these scene bodies,
        # measured in private tmux. The two numbers in CUP are 1-based.
        for frame, draft, columns, rows, cursor in [
            ("fresh", "", 120, 40, "37;1"),
            ("fresh", "", 200, 50, "37;1"),
            ("idle", "[m123456] Read: atm inbox --id m123456", 120, 40, "37;39"),
        ]:
            with self.subTest(frame=frame, columns=columns, rows=rows):
                result = render("pi", frame, draft, columns=columns, rows=rows)
                self.assertTrue(result.terminal.endswith(f"\x1b[{cursor}H"))

    def test_pi_runtime_cursor_counts_authored_trailing_spaces(self):
        # Synthetic: explicit draft whose two spaces are typed, not grid padding.
        result = render("pi", "idle", "ok  ")
        self.assertEqual(result.lines[36], "ok  ")
        self.assertEqual(result.cursor, (4, 36))

    def test_real_draft_value_replays_captured_styling(self):
        for mode, variant in [("claude", "rich-enabled"), ("codex", "rich")]:
            result = render(mode, "fresh", "baseline draft 123", variant, 100, 30)
            self.assertIn("different-draft", result.source)
            self.assertIsNotNone(result.styled_lines)
            self.assertIn("baseline draft 123", "\n".join(result.lines))

    def test_claude_selected_trust_uses_real_selected_frame(self):
        result = render("claude", "folder-trust", selection=2)
        self.assertIn("selected-120x40", result.source)
        self.assertIn("❯ Yes, I trust this folder", "\n".join(result.lines))

    def test_configured_folder_mutates_only_trust_path_and_escapes_controls(self):
        result = scene.render_state(SPECS, ASSETS, "claude", "folder-trust", "", "u5",
                                    120, 40, 1, folder="/fixture/custom\x1b[2J")
        text = "\n".join(result.lines)
        self.assertIn(" /fixture/custom\\x1b[2J", text)
        self.assertIn("❯ No, exit", text)
        self.assertNotIn("\x1b", text)
        self.assertNotIn("/fixture/xxxx", text)

    def test_numbered_modal_selection_moves_marker_not_editor(self):
        for frame in ["permission", "hooks-review", "folder-trust", "worktree"]:
            result = render("codex", frame, "ignored", selection=2)
            text = "\n".join(result.lines)
            self.assertIn("› 2.", text)
            self.assertNotIn("› 1.", text)
            self.assertNotIn("ignored", text)

    def test_codex_new_draft_is_real_completion_menu(self):
        result = render("codex", "idle", "/new")
        self.assertIn("clear-poll-00", result.source)
        self.assertIn("› /new", "\n".join(result.lines))

    def test_small_viewport_removes_blank_padding_before_dialog_content(self):
        result = render("codex", "update", columns=100, rows=32)
        text = "\n".join(result.lines)
        self.assertIn("Update available", text)
        self.assertIn("› 1. Update now", text)
        self.assertIn("esc skip", text)

    def test_synthetic_small_viewport_never_wraps_or_overflows(self):
        from screens import cell_width
        result = render("pi", "idle", "界" * 100 + "\nsecond", columns=86, rows=24)
        self.assertEqual(len(result.lines), 24)
        self.assertTrue(all(cell_width(line) <= 86 for line in result.lines))

    def test_narrow_split_is_refused_instead_of_clipping_required_chrome(self):
        for mode, minimum in [("codex", "80x19"), ("pi", "86x19")]:
            for columns, rows in [(60, 40), (120, 18)]:
                with self.subTest(mode=mode, size=(columns, rows)):
                    with self.assertRaisesRegex(ValueError, f"requires at least {minimum}"):
                        render(mode, "fresh", columns=columns, rows=rows)


if __name__ == "__main__":
    unittest.main()
