# Google Workspace 연동

MAI Owner 전용 네이티브 도구: google_drive, google_sheets, google_docs, google_calendar, google_tasks, google_gmail.
서버에서 직접 Google API를 호출하며, 로컬 일정(calendar_*)과 Google Calendar는 별개다.
파일 검색/메타데이터 변경, 문서 조회/생성/편집, 시트 값/수식 편집, 일정 및 할 일 관리, Gmail 검색/조회/초안/발송/라벨 관리가 가능하다.
Drive 바이너리 파일 업로드/다운로드, 자동 동기화, Gmail 첨부파일 다운로드는 아직 지원하지 않는다.

## 최초 연결 (호스트 PC에서 1회)

1. Google Cloud Console에서 프로젝트를 생성하고 Drive API, Sheets API, Docs API, Calendar API, Tasks API, Gmail API를 활성화한다.
2. OAuth 동의 화면을 설정하고, 외부 앱 테스트 상태라면 본인 Google 계정을 테스트 사용자로 등록한다.
3. OAuth 클라이언트 ID 유형을 데스크톱 앱으로 선택하고 JSON을 다운로드한다. 이 파일은 Git 저장소 외부에 보관한다.
4. MAI Python 환경에서 `python -m pip install google-auth-oauthlib`을 실행한다. Portable 환경에서는 해당 python.exe 사용.
5. python/ 폴더에서 `python scripts/google_connect.py --owner <MAI 로그인 ID> --client <다운로드한 JSON 경로>`를 실행한다. 호스트 브라우저에서 로그인 및 권한 승인.
6. 기존에 다섯 서비스만 승인했다면 Gmail 권한을 포함하여 다시 연결한다. 실제 연결을 확인하려면 MAI에게 구글 할 일 목록 또는 드라이브 파일 목록 조회를 요청한다.

OAuth 권한은 기존 개인 파일을 조회/수정하기 위한 Drive 전체 및 Docs/Sheets/Calendar/Tasks 읽기·쓰기와 Gmail 읽기·쓰기/발송 권한이다. 토큰은 Owner 내부 DB ID별로 분리하여 .mai-local/google/에 저장하고 Git에 포함하지 않는다. Windows에서는 해당 MAI 운영체제 계정의 파일 접근 권한을 유지해야 한다. 모델에는 토큰을 전달하지 않는다. 연결은 호스트에서 수행하고 Trial 계정은 도구에 접근할 수 없다. 데이터 조회 결과는 사용 중인 메인 모델에 전달될 수 있다.

테스트 모드 외부 OAuth 앱의 갱신 토큰은 만료될 수 있다. 인증 오류가 발생하면 다시 연결한다.
연결 해제: `python scripts/google_connect.py --owner <MAI 로그인 ID> --disconnect`. Google 계정의 타사 연결 설정에서 권한을 취소하면 서버 측 권한도 해제된다.

참고: https://developers.google.com/identity/protocols/oauth2/native-app
