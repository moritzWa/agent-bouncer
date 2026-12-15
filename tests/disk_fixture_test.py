"""Compile the real generated fixture, without mounting or spawning anything."""
import ast
from pathlib import Path
import unittest


class WriterSyntaxTests(unittest.TestCase):
    def test_real_writer_with_quoted_space_paths_is_valid_multiline_python(self):
        source = Path(__file__).with_name("disk_e2e.py")
        tree = ast.parse(source.read_text())
        # Load only the actual pure generator, not the script's Linux-only driver.
        generator = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "writer_script")
        namespace = {}
        exec(compile(ast.Module(body=[generator], type_ignores=[]), str(source), "exec"), namespace)
        directory = Path("/fixture with spaces/owner's \"quoted\" directory")
        writer = namespace["writer_script"](directory / "fill", directory / "marker", directory / "stop")
        parsed = ast.parse(writer)
        self.assertIsInstance(parsed.body[-1], ast.While)
        self.assertIn(repr(str(directory / "stop")), writer)
        compile(writer, "<fixture-writer-regression>", "exec")


if __name__ == "__main__":
    unittest.main()
