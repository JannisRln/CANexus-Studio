"""Export standalone XCP reference screens to PNG using an installed Playwright browser.

Usage: python render-reference.py /path/to/output
This is design tooling only, not a runtime dependency.
"""
from pathlib import Path
import argparse

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    from playwright.sync_api import sync_playwright
    args.output.mkdir(parents=True, exist_ok=True)
    source = Path(__file__).resolve().parent
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        for theme in ("dark", "light"):
            page = browser.new_page(viewport={"width": 1280, "height": 720}, device_scale_factor=1, color_scheme=theme)
            for path in sorted(source.glob("[0-9][0-9]-*.html")):
                page.goto(path.as_uri(), wait_until="load")
                page.screenshot(path=str(args.output / f"{path.stem}-{theme}.png"), full_page=True)
            page.close()
        browser.close()

if __name__ == "__main__":
    main()
