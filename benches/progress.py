"""Measures the same tasks with the code of several steps, and prints a Markdown table.

    python benches/progress.py step-07-writes step-09-indexes .

Each argument is a branch or a commit. A dot means the files as they are now. The script puts the
old code into a temporary directory, adds the benchmark from this checkout, and builds it. Then
all programs run in turns, so a busy moment of the computer hits every step.
"""

import argparse
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
BENCH = '\n[[bench]]\nname = "progress"\nharness = false\n'


def checkout(step, directory):
    """Copies the files of a commit or of this checkout, and adds the benchmark to them.

    All files get a new time. Otherwise Cargo thinks that they are older than the last build, and
    uses the library of another step.
    """
    directory.mkdir()
    if step == ".":
        command = ["git", "ls-files", "--cached", "--others", "--exclude-standard"]
        names = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, encoding="utf-8")
        for name in filter(lambda name: (ROOT / name).exists(), names.stdout.splitlines()):
            (directory / name).parent.mkdir(parents=True, exist_ok=True)
            (directory / name).write_bytes((ROOT / name).read_bytes())
    else:
        archive = subprocess.run(["git", "archive", step], cwd=ROOT, check=True, capture_output=True)
        subprocess.run(["tar", "-x", "-m"], cwd=directory, input=archive.stdout, check=True)
    for name in ["progress.rs", "common/mod.rs"]:
        target = directory / "benches" / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes((ROOT / "benches" / name).read_bytes())
    manifest = directory / "Cargo.toml"
    text = manifest.read_text(encoding="utf-8")
    if 'name = "progress"' not in text:
        manifest.write_text(text.replace("\n[lints", BENCH + "\n[lints", 1), encoding="utf-8")


def build(directory, target):
    """Builds the benchmark, and returns the path of the program.

    The next step uses the same file name in `target`, so each step keeps its own copy.
    """
    command = ["cargo", "bench", "--bench", "progress", "--no-run", "--target-dir", str(target)]
    for _ in range(3):
        run = subprocess.run(command, cwd=directory, capture_output=True, encoding="utf-8")
        found = re.search(r"Executable .*\((.*)\)", run.stderr)
        if found:
            return pathlib.Path(shutil.copy(directory / found[1], directory))
        # On Windows, a virus scanner can block a new file for a moment.
        if "LNK1104" not in run.stderr:
            break
    raise SystemExit(run.stderr)


def measure(program, *arguments):
    """Runs the program once, and returns the microseconds of each task, or None."""
    run = subprocess.run([program, *arguments], capture_output=True, encoding="utf-8")
    if run.returncode:
        raise SystemExit(run.stderr)
    lines = [line.split("\t") for line in run.stdout.splitlines()]
    return {name: None if time == "-" else float(time) for name, time in lines}


def show(times):
    if None in times:
        return "-"
    times = sorted(times)
    middle = statistics.median(times)
    scale, unit = (1000, "ms") if middle >= 1000 else (1, "µs")
    digits = 0 if middle / scale >= 100 else 1
    low, middle, high = (f"{time / scale:.{digits}f}" for time in (times[0], middle, times[-1]))
    return f"{middle} {unit} ({low} to {high})"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("steps", nargs="+", help="branches or commits, or a dot for these files")
    parser.add_argument("--rounds", type=int, default=7)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="literust-progress-") as temporary:
        temporary = pathlib.Path(temporary)
        programs = {}
        for number, step in enumerate(options.steps):
            directory = temporary / f"step{number}"
            checkout(step, directory)
            # All steps use the same build of SQLite. It takes longer than everything else.
            programs[step] = (build(directory, temporary / "target"),)
            print("built", step, file=sys.stderr)
        if len({program.read_bytes() for program, in programs.values()}) < len(programs):
            raise SystemExit("two steps have the same program, so the numbers would be wrong")
        programs["SQLite"] = (programs[options.steps[-1]][0], "sqlite")

        results = {step: [] for step in programs}
        for number in range(options.rounds):
            order = list(programs)
            # Nobody is always the first or the last one.
            for step in order[number % len(order):] + order[:number % len(order)]:
                results[step].append(measure(*programs[step]))

    names = [step.removeprefix("origin/") if step != "." else "now" for step in programs]
    print("| Task |", " | ".join(names), "|")
    print("|---" * (len(programs) + 1) + "|")
    for task in results["SQLite"][0]:
        cells = [show([result[task] for result in results[step]]) for step in programs]
        print(f"| {task} |", " | ".join(cells), "|")


if __name__ == "__main__":
    main()
