from pathlib import Path
from playwright.sync_api import sync_playwright
p=Path("mai/app/static")
html=(p/"index.html").read_text(encoding="utf-8")
style=html[html.index("<style>"):html.index("</style>")+8]
header=html[html.index("<header>"):html.index("</header>")+9]
with sync_playwright() as playwright:
    browser=playwright.chromium.launch(headless=True)
    for width in (390,1280):
        page=browser.new_page(viewport={"width":width,"height":800})
        page.set_content(style+header)
        page.add_script_tag(path=str(p/"header-menu.js"))
        page.evaluate("""() => {
            const m=document.querySelector('#model-select'), v=document.querySelector('#tts-voice-select');
            m.replaceChildren(...['local-model','openrouter:vendor/model','vercel:vendor/model','requesty:vendor/model'].map(s=>new Option(s,s)));
            m.value='openrouter:vendor/model'; v.replaceChildren(new Option('Default',''),new Option('Voice A','a'));
            window.changes=[]; m.addEventListener('change',()=>changes.push(m.value)); v.addEventListener('change',()=>changes.push(v.value));
        }""")
        page.locator("#header-menu-toggle").click()
        assert page.locator("#header-menu-panel").is_visible()
        bounds=page.locator("#header-menu-panel").bounding_box()
        assert bounds["x"]>=0 and bounds["x"]+bounds["width"]<=width
        page.locator('[data-menu-section=provider]').click()
        assert page.locator("#menu-options").get_by_role("option",name="Local (llama.cpp)").is_visible()
        page.get_by_role("option",name="Vercel AI Gateway").click()
        assert page.locator("#model-select").evaluate("(e)=>e.value")=="openrouter:vendor/model"
        assert page.locator("#menu-options .menu-option").count()==1, page.locator("#menu-options").inner_text()
        page.locator("#menu-option-search").fill("vendor/model")
        page.locator("#menu-options").get_by_role("option",name="vercel:vendor/model").click()
        assert page.evaluate("changes")==["vercel:vendor/model"]
        page.locator("#header-menu-toggle").click()
        page.locator('[data-menu-section=voice]').click()
        page.locator("#menu-options").get_by_role("option",name="Voice A").click()
        assert page.evaluate("changes")==["vercel:vendor/model","a"]
        page.locator("#header-menu-toggle").click()
        page.keyboard.press("Escape")
        assert not page.locator("#header-menu-panel").is_visible()
        page.close()
    browser.close()
print("PASS: menu model/voice/provider selection, desktop/mobile width, keyboard dismissal")
