"""Run bytefield-svg, then add the gradient background to the -o output file."""
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, "/usr/local/bin")
from add_svg_background import add_gradient_background  # noqa: E402

CLI = "/opt/bytefield/node_modules/bytefield-svg/cli.js"


def output_path(args):
    for index, arg in enumerate(args[:-1]):
        if arg == "-o":
            return Path(args[index + 1])
    return None


def main():
    args = sys.argv[1:]
    result = subprocess.run(["node", CLI, *args], check=False)
    if result.returncode != 0:
        sys.exit(result.returncode)
    output = output_path(args)
    if output is not None and output.is_file():
        add_gradient_background(output)


if __name__ == "__main__":
    main()
