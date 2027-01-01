"""Exercise actual Chromium scroll geometry with simulated keyboard viewport events."""
from pathlib import Path
from playwright.sync_api import sync_playwright

html=Path("mai/app/static/index.html").read_text(encoding="utf-8")
style=html[html.index("<style>"):html.index("</style>")+8]
source=html[html.index("  let stickToBottom=true;"):html.index("  function syncSendButton()")]
assert "syncSendButton();$input.focus({preventScroll:true});}});" in html
with sync_playwright() as playwright:
    browser=playwright.chromium.launch(headless=True)
    page=browser.new_page(viewport={"width":390,"height":820},is_mobile=True,has_touch=True)
    page.set_content(style+'''<div id="app" style="display:flex">
    <header><div class="header-top">MAI</div></header>
    <div id="messages"><div class="msg-row user" style="height:250px">Previous message</div>
    <div class="msg-row mai"><div class="content-wrap"><div class="bubble" id="answer">Completed answer</div></div></div></div>
    <div id="input-area"><div id="msg-input" contenteditable="true" aria-label="Message"></div></div></div>''')
    page.evaluate("""() => {
        const vv=new EventTarget();
        Object.assign(vv,{height:820,offsetTop:0,scale:1});
        Object.defineProperty(window,'visualViewport',{value:vv,configurable:true});
        window.changeViewport=(height,offsetTop=0)=>{
            vv.height=height;vv.offsetTop=offsetTop;
            vv.dispatchEvent(new Event('resize'));
            vv.dispatchEvent(new Event('scroll'));
        };
    }""")
    page.add_script_tag(content="const $app=document.getElementById('app'),$messages=document.getElementById('messages');\n"+source+"""
        window.alignAnswer=()=>scrollToAnswerStart({bubble:document.getElementById('answer')});
        window.queueBottom=()=>scrollToBottom('smooth',true);
    """)
    def aligned(height,offset=0):
        page.wait_for_function("""([height,offset]) => {
            const a=document.getElementById('app').getBoundingClientRect(),
                  m=document.getElementById('messages'),
                  h=document.querySelector('header').getBoundingClientRect(),
                  b=document.getElementById('answer').getBoundingClientRect(),
                  input=document.getElementById('input-area').getBoundingClientRect(),
                  top=m.getBoundingClientRect().top+parseFloat(getComputedStyle(m).paddingTop);
            return Math.abs(a.height-height)<1 && Math.abs(a.top-offset)<1 &&
                   Math.abs(b.top-top)<2 && b.top>=h.bottom && input.bottom<=offset+height+1;
        }""",arg=[height,offset],timeout=3000)
    # Queued follow-bottom must lose to final alignment. Short answer must
    # also be alignable when the keyboard changes the available message height.
    page.evaluate("queueBottom();alignAnswer()")
    aligned(820)
    page.locator("#msg-input").focus()
    page.evaluate("changeViewport(440,28)")
    aligned(440,28)
    assert page.locator("#msg-input").evaluate("(e)=>document.activeElement===e")
    page.evaluate("document.querySelector('header').style.minHeight='96px'")
    aligned(440,28)
    page.evaluate("changeViewport(820)")
    aligned(820)
    # Long answers can be read without being pulled back by resize.
    page.locator("#answer").evaluate("(e)=>e.textContent='Long answer '.repeat(800)")
    page.evaluate("alignAnswer()")
    aligned(820)
    page.locator("#messages").dispatch_event("wheel",{"deltaY":300})
    page.locator("#messages").evaluate("(e)=>e.scrollTop+=300")
    page.evaluate("changeViewport(440)")
    page.wait_for_function("document.getElementById('app').getBoundingClientRect().height===440")
    page.wait_for_timeout(100)
    assert page.locator("#answer").bounding_box()["y"]<page.locator("#messages").bounding_box()["y"]
    page.close()
    browser.close()
print("PASS: keyboard resize/offset, real header height, retained focus, short/long answer and manual scroll")
