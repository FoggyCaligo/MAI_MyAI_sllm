"""Exercise the actual composer keyboard handler with Chromium."""
from pathlib import Path
import re
import pytest

ROOT = Path(__file__).resolve().parents[1]
CODE = (ROOT / "mai/app/static/index.html").read_text(encoding="utf-8")
HANDLER = re.search(r"  const mobileComposer = .*?\n  syncSendButton\(\);", CODE, re.S).group().rsplit("\n  syncSendButton();", 1)[0]


@pytest.mark.parametrize("mobile", [False, True])
def test_composer_keyboard(mobile):
    from playwright.sync_api import sync_playwright
    chrome = Path(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
    options = {"executable_path":str(chrome)} if chrome.exists() else {}
    with sync_playwright() as p:
        try:
            browser = p.chromium.launch(**options)
        except Exception as exc:
            pytest.skip(f"Chromium not installed: {exc}")
        page = browser.new_page(is_mobile=mobile, has_touch=mobile, viewport={"width":390 if mobile else 1200,"height":800},
                                user_agent="Mozilla/5.0 (Linux; Android 17) Mobile" if mobile else "Mozilla/5.0 (Windows NT 10.0)")
        page.set_content('<form><div id="msg-input" contenteditable="true"></div><button>Send</button></form>')
        page.evaluate("""() => {window.count=0; const $input=document.querySelector('#msg-input'); const $form=document.querySelector('form'); $form.addEventListener('submit',e=>{e.preventDefault();window.count++}); """+HANDLER+"}")
        edit = page.locator("#msg-input")
        edit.focus()
        edit.press("A")
        edit.press("Enter")
        assert page.evaluate("window.count") == (0 if mobile else 1)
        if mobile:
            assert "\n" in edit.inner_text()
        edit.press("Shift+Enter")
        assert "\n" in edit.inner_text()
        assert page.evaluate("window.count") == (0 if mobile else 1)
        edit.evaluate("(el)=>el.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',isComposing:true,bubbles:true}))")
        assert page.evaluate("window.count") == (0 if mobile else 1)
        page.get_by_role("button").click()
        assert page.evaluate("window.count") == (1 if mobile else 2)
        browser.close()
