<!-- BEGIN project memory -->
# Hyperfinder 작업 메모

- NTFS 파일을 인덱싱하는 Windows 검색 도구.
- 기준 파일 및 폴더 `src`, `scripts`, `tests`, `build.ps1`, `release-notes.md`.
- GUI 종료 후에도 백그라운드 인덱서가 갱신을 이어가는지 확인한다. 검색과 Explorer 드래그가 갱신에 막히지 않도록 실제 화면과 UI Automation을 검증한다.
- 같은 인덱스 스냅샷에서 성능을 비교하고 새 빌드를 실행해 확인한다. `build.ps1`의 build, run, test 명령과 릴리스 문서를 확인한다.
- 대규모 검색 변경은 동일한 C: 인덱스 사본으로 `fixed_snapshot_interactive_order`와 `interactive_input_to_paint`를 실행한다. GUI 측정은 `HYPERFINDER_PROFILE_CACHE`, `HYPERFINDER_PROFILE_ORACLE`, `HYPERFINDER_PROFILE_OUT`을 지정하며 첫 실행은 비교 기준 행을 만든다. 전후 빌드를 교대로 실행해 첫 입력과 반복 입력을 구분하고 GUI와 서비스의 Private Bytes를 따로 기록한다.
- 같은 버전의 `tests/startup_profile.rs`와 릴리스 매니페스트를 양쪽 빌드에 적용한다. 원본 행·이름·폴더를 그대로 두고 감시 루트만 빈 임시 폴더로 분리한다. `scripts/measure-interactive.ps1`로 각 3회 교차 측정 후 `scripts/summarize-interactive.ps1 -Directory <결과 폴더>`로 집계한다. 합산 최고치는 같은 시점의 GUI와 서비스 샘플을 더한 값 중 가장 큰 값이다.
- 파일 드롭을 바꾸면 `IDataObject::GetData`로 실제 유니코드 전체 경로와 텍스트 형식 제공 여부를 확인한다. 탐색기 복사, 텍스트 우선 수신 창, 외부 전송이 없는 브라우저 로컬 첨부 영역을 구분해 검증한다. 한글 파일명과 서로 다른 폴더의 동명 파일은 대상에서 내용까지 대조한다.
- 전체 순서 검증은 같은 스냅샷의 기존 빌드에서 구한 120개 조합의 결과 수와 해시 파일을 `HYPERFINDER_BASELINE_SIGNATURES`로 지정한다. 비교 파일과 사용자 인덱스는 배포물에 넣지 않는다.
- 추가 캐시의 비용은 동일한 소스와 옵션에서 임시 사본의 `HISTORY_BYTES`, `VIEWPORT_CACHE_BYTES`, `MAX_LINES`만 0으로 바꾼 빌드와 비교한다. 기존 릴리스 대비 결과와 이 비교는 구분한다.
- Windows 배포는 Inno Setup 6과 한국어 언어 파일을 사용한다. scripts/package.ps1에서 설치 파일, 자동 업데이트용 Hyperfinder.exe, ZIP과 SHA256SUMS.txt를 만들고 게시 전 scripts/verify-release.ps1로 GitHub 초안의 네 파일을 대조한다. 설치 시험은 기존 설치와 바로가기가 없는 경로에서만 하고 사용자의 실행 중인 앱과 서비스는 유지한다.
- 이 프로젝트의 작업 방식이나 재사용할 검증 절차가 확정되면 이 섹션을 갱신한다.
- 검색 문법과 초성은 같은 고정 사본에서 `search_language`의 `fixed_snapshot_new_language_oracle`로 전체 행을 대조한다. 창 단축키와 미리보기는 `search_tools_ui`, 접근성은 `accessibility_ui`로 확인한다.
- 상주 인덱서의 전후 비교에는 공개된 세대의 NTFS 사본을 `HYPERFINDER_NTFS_SNAPSHOT`에 지정한다. 두 릴리스의 라이브러리 테스트 실행 파일에 `src/ntfs_profile.rs`의 `fixed_resident_checkpoints`를 동일하게 포함하고 `scripts/measure-resident.ps1 -BaselineTest <기존> -CandidateTest <신규> -Snapshot <사본>`으로 비교하고 `scripts/summarize-resident.ps1 -Directory <결과 폴더>`로 집계한다. 저장 직후와 과정 중 최고 메모리, 실제 서비스 관측값은 구분한다.
- `background_updates`의 두 시험은 창과 프로세스 환경을 공유하므로 순차 실행한다. 입력부터 그리기까지 시간을 측정할 때는 다른 빌드나 화면 시험과 겹치지 않게 한다.
- 로컬 패키지는 `scripts/package.ps1 -Version <버전> -OutputDirectory target/release-v<버전>`으로 만들 수 있다. 등록된 서비스와 사용자 실행 파일을 건드리지 않고 복사본으로 `real_images_copy_lock_and_rollback`을 실행하며 실제 관리자 승인을 거친 검증과 구분한다.
- 신규 저장 지연은 `resident_updates`에서 서비스 기준 목록을 고정하고 기존 폴더, 새 하위 폴더, 제외 경로, 이름 변경과 삭제를 먼저 확인한다. 실사용 측정은 고유 검색어로 결과가 0건이 된 뒤 파일을 닫은 시점부터 결과 목록에 나타날 때까지 각각 20회 기록한다. 저장 중 표본은 `indexer-events.jsonl`의 `checkpoint` 시작 시각(`generation`, 나노초)과 `elapsed_ms`로 대조한다. 앱 종료 상태의 `resident_service_live`는 새로고침을 요청하지 않는다. 적용 후에는 서비스 버전뿐 아니라 여러 차례의 저장 완료, 변경 목록 발행 재개, 전체 스캔 횟수 유지까지 확인한다.
- 크롬 다운로드 지연은 임시 프로필과 로컬 HTTP 다운로드로 최종 파일명 확정 후 숨긴 창 복원, 즉시 입력 순서를 재현한다. 미리 검색어를 입력한 경우와 구분하고 빈 검색창, 동명 파일, 한글, 연속 다운로드, 새 프로세스 시작도 확인한다. 격리한 GUI의 `HYPERFINDER_DOWNLOAD_TRACE=1` 표준 오류에서 `notify`, `scan`, `patch`, `read`, `query`, `search`, `publish` 시각(Unix 마이크로초)을 대조한다. 첫 결과의 건수와 실제 목록에 나타난 시점을 따로 기록한다. `scan`과 `patch` 마지막 값은 소요 마이크로초다.
<!-- END project memory -->
