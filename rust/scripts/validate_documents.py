# Optional development interoperability check; no Python is used by MAI runtime.
from pathlib import Path
from subprocess import run
import json,zipfile,tempfile,atexit
from docx import Document
from openpyxl import Workbook,load_workbook
from openpyxl.styles import Font
from pptx import Presentation
from reportlab.pdfgen.canvas import Canvas
from pypdf import PdfReader
temporary=tempfile.TemporaryDirectory(prefix='mai-document-validation-')
atexit.register(temporary.cleanup)
root=Path(temporary.name)
repo=Path(__file__).resolve().parents[2]
def tool(name,arguments,fail=False):
 p=run(['cargo','run','--quiet','--locked','--manifest-path',str(repo/'rust/Cargo.toml'),'-p','mai-runtime','--example','document_probe','--',str(root),name,json.dumps(arguments,ensure_ascii=False)],capture_output=True,text=True)
 if fail: assert p.returncode!=0;return
 assert p.returncode==0,p.stderr
 return json.loads(p.stdout)
def edit(file,action):return tool('document_edit',{'path':file,'action':action})
passed=[]
doc=Document();doc.add_paragraph('old',style='Heading 1');t=doc.add_table(rows=2,cols=2);t.cell(1,1).text='old cell';doc.save(root/'a.docx')
with zipfile.ZipFile(root/'a.docx','a') as z:z.writestr('custom/keep.txt',b'exact-unchanged')
edit('a.docx',{'operation':'docx_set_paragraph','paragraph':1,'text':'한글 & <updated>'})
edit('a.docx',{'operation':'docx_set_table_cell','table':1,'row':2,'column':2,'text':'새 셀'})
doc=Document(root/'a.docx');assert doc.paragraphs[0].text=='한글 & <updated>';assert doc.paragraphs[0].style.name=='Heading 1';assert doc.tables[0].cell(1,1).text=='새 셀'
with zipfile.ZipFile(root/'a.docx') as z:assert z.testzip() is None;assert z.read('custom/keep.txt')==b'exact-unchanged'
merged=Document();table=merged.add_table(rows=3,cols=3);table.cell(0,0).merge(table.cell(0,1)).text='horizontal';table.cell(1,2).merge(table.cell(2,2)).text='vertical';merged.save(root/'merged.docx')
edit('merged.docx',{'operation':'docx_set_table_cell','table':1,'row':1,'column':2,'text':'가로 병합'})
edit('merged.docx',{'operation':'docx_set_table_cell','table':1,'row':3,'column':3,'text':'세로 병합'})
merged=Document(root/'merged.docx');assert merged.tables[0].cell(0,0).text=='가로 병합';assert merged.tables[0].cell(0,1).text=='가로 병합';assert merged.tables[0].cell(1,2).text=='세로 병합';assert merged.tables[0].cell(2,2).text=='세로 병합'
passed.append('DOCX paragraph/table, Korean/XML escaping, paragraph style and unrelated ZIP members')
w=Workbook();s=w.active;s.title='데이터';s['A1']='header';s['B2']=3;s['B2'].number_format='#,##0.00';s['B2'].font=Font(bold=True);w.save(root/'a.xlsx')
edit('a.xlsx',{'operation':'xlsx_set_cell','sheet':'데이터','cell':'B2','value':42})
edit('a.xlsx',{'operation':'xlsx_set_cell','sheet':'데이터','cell':'C1','value':'=SUM(A2:B2)'})
edit('a.xlsx',{'operation':'xlsx_set_cell','sheet':'데이터','cell':'A4','value':'추가 행'})
w=load_workbook(root/'a.xlsx');s=w['데이터'];assert s['B2'].value==42;assert s['B2'].font.bold;assert s['B2'].number_format=='#,##0.00';assert s['C1'].value=='=SUM(A2:B2)';assert s['A4'].value=='추가 행';assert s.max_row==4;w.close()
passed.append('XLSX values/formula/new row, existing style and dimensions')
p=Presentation();slide=p.slides.add_slide(p.slide_layouts[0]);slide.shapes[0].text='old title';p.save(root/'a.pptx')
edit('a.pptx',{'operation':'pptx_set_shape_text','slide':1,'shape':1,'text':'바뀐 제목\n둘째 줄'})
p=Presentation(root/'a.pptx');assert p.slides[0].shapes[0].text=='바뀐 제목\n둘째 줄'
passed.append('PPTX text shape, Korean and paragraph breaks')
c=Canvas(str(root/'a.pdf'));c.drawString(72,700,'First page');c.showPage();c.drawString(72,700,'Second page');c.save()
edit('a.pdf',{'operation':'pdf_rotate_page','page':1,'degrees':90});assert PdfReader(root/'a.pdf').pages[0].rotation==90
v=tool('document_read',{'path':'a.pdf'});assert v['details']['page_count']==2;assert 'First page' in v['text']
edit('a.pdf',{'operation':'pdf_delete_page','page':2});assert len(PdfReader(root/'a.pdf').pages)==1
before=(root/'a.pdf').read_bytes();tool('document_edit',{'path':'a.pdf','action':{'operation':'pdf_delete_page','page':1}},True);assert (root/'a.pdf').read_bytes()==before
passed.append('PDF extraction, rotation/deletion, last-page rejection without mutation')
(root/'a.csv').write_text('가,나\n1,2\n',encoding='cp949')
tool('document_edit',{'path':'a.csv','encoding':'cp949','action':{'operation':'csv_set_cell','row':2,'column':2,'value':'수정'}})
assert '수정' in (root/'a.csv').read_text(encoding='cp949');assert '가\t나' in tool('document_read',{'path':'a.csv','encoding':'cp949'})['text']
passed.append('CSV CP949 read/write without fallback')
for f in ['a.docx','a.xlsx','a.pptx']:assert tool('document_read',{'path':f})['text']
print(json.dumps({'passed':passed,'count':len(passed)},ensure_ascii=False,indent=2))
