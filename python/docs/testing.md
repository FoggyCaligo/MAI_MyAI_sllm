# MAI Python 회귀 테스트

저장소의 `python/`에서 개발 의존성을 설치한 뒤 실행한다.

```bash
cd python
python -m pip install -e ".[dev]"
bash scripts/test-mai.sh contracts
bash scripts/test-mai.sh all
```

스크립트는 자신의 위치를 기준으로 `python/`으로 이동한다. `contracts`는 네이티브 도구 프롬프트·카탈로그 JSON·스키마·실행 문맥·host/client 라우팅을, `all`은 전체 Python 테스트를 검사한다. 실패하면 0이 아닌 종료 코드를 반환한다.

Windows에서는 Git Bash, Linux에서는 Bash로 실행한다. 직접 실행할 때는 `python/`에서 `python -m pytest -q tests`를 사용한다. Rust 검증은 저장소의 `rust/`에서 `cargo test --workspace --locked`로 실행하며 Linux·Windows CI로도 확인한다.
