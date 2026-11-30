# NDR — Windows용 듀얼 패널 파일 관리자

<img src="assets/ndr-icon.png" alt="NDR 아이콘" width="96">

NDR은 Rust로 개발하는 Windows x64용 파일 관리자입니다. NexusFile의 키보드 중심 조작과 두 패널 구조를 참고해, 익숙한 파일 관리 방식에 대용량 목록 처리, 폴더 용량 캐시, 네트워크 탐색, 암호화 폴더 등의 기능을 더했습니다.

**[최신 버전 다운로드](https://github.com/UzuCore/NDR/releases/latest)** · [전체 릴리즈](https://github.com/UzuCore/NDR/releases) · [변경 이력](https://github.com/UzuCore/NDR/commits/main/) · [문제 제보](https://github.com/UzuCore/NDR/issues)

## 주요 기능

| 분야 | 지원 기능 |
| --- | --- |
| 파일 관리 | 듀얼 패널, 복사·이동·삭제·이름 변경, 정렬·그룹화, 파일 속성 및 설명 |
| 탐색 | 폴더 트리, 즐겨찾기, 작업 폴더, 키보드 단축키와 기능키 사용자 설정 |
| 압축 | 압축 파일 탐색, 압축·해제, 7zip+ 연동 |
| 네트워크 | Windows 네트워크 경로, FTP 패널, WSL 파일 처리 |
| 폴더 도구 | 폴더 용량 표시·캐시, 파일 및 폴더 비교 |
| 화면 | GitHub·Nexus·Classic 테마, 파일 색상표, 툴바 아이콘, 글꼴 설정 |
| 다국어 | 한국어를 포함한 40개 언어 선택 |
| 보안 | WinFsp 기반 단일 파일 암호화 폴더(.ndr, 실험 기능) |
| 업데이트 | GitHub Release 확인, 전체 패키지 무결성 검사 및 자동 재시작 |

## 최근 개발 현황

- **UI 경량화:** Slint를 현재 빌드에서 제거했습니다. 설정창을 기존 egui 내부 팝업으로 통합하고 Fluent 스타일의 슬라이더, 선택 컨트롤, 숫자 입력, 버튼과 정렬을 개선했습니다.
- **사용성:** 설정 탭 전환·작은 화면 레이아웃, 키보드 포커스 및 IME 입력 처리, 밝은·어두운 테마 대응을 지속 개선하고 있습니다.
- **목록 처리:** 로컬 디렉터리 변경 감지에 따라 수정·추가·삭제된 항목을 부분 갱신합니다. 캐시 용량과 수명은 제한하며, 검증할 수 없는 변경은 전체 재조회합니다. 캐시 만료 시점에만 정리 작업을 수행하고, 사용 중인 캐시와 저장된 캐시의 메모리 계수를 중복 없이 관리합니다.
- **폴더 용량 및 비교:** 디렉터리별 체크포인트, 경로 메모리 재사용, 로컬 네이티브 파일 정보 조회를 적용합니다. WSL은 작은 폴더와 넓은 디렉터리 트리에 다른 조회 경로를 사용합니다.
- **파일 처리:** 파일 복사·이동·검증, 취소 처리와 메타데이터 보존을 지속 점검합니다. 파일 내용 비교 버퍼는 작은 파일의 경우 4KiB씩 시작해 필요에 따라 늘어납니다.
- **배포:** Actions에서 테스트와 패키징을 통과한 main 빌드는 기본적으로 공개 릴리즈를 생성하며, 게시한 파일의 해시와 커밋도 확인합니다.

### 확인된 성능 및 검수 기록

아래는 2026년 11월 30일의 개발 검수 기록입니다. 최신 배포 파일은 위의 릴리즈 링크에서 확인할 수 있습니다.

| 시험 | 기존 참조 방식 | 개선 방식 |
| --- | ---: | ---: |
| 로컬 파일 10,000개 메타데이터 조회 | 660.64ms | 102.54ms |
| 대용량 두 폴더 비교 | 1,782.39ms | 292.38ms |
| WSL 파일 1,200개 폴더 용량 계산 | 992.21ms | 193.90ms |

측정값은 격리된 테스트 데이터와 개발용 빌드에서 얻은 중앙값입니다. 저장장치, 파일 구성, Windows·WSL 환경에 따라 달라지며 모든 작업의 속도 향상을 보장하지 않습니다.

Build 70 이후 현재 개발 소스 기준 자동 회귀 테스트 911개 통과(실패 0건), 파일 비교·복사·이동·압축·해제 및 데이터 일치 검사를 수행했습니다. 이전 단계에서 40개 언어 설정창 레이아웃 1,800건, 20,000개 파일의 실제 변경 감지, 설정창 300회 반복 호출도 검수했습니다. 일부 작은 화면 번역의 말줄임, 실제 SMB 서버, 물리적인 다중 모니터 DPI·IME와 장시간 실사용은 계속 검증하고 있습니다.

## 설치 및 실행

1. [최신 릴리즈](https://github.com/UzuCore/NDR/releases/latest)에서 `NDR-windows-x64.zip`을 다운로드합니다.
2. 원하는 폴더에 **ZIP 전체**를 압축 해제합니다.
3. 압축을 푼 폴더에서 `NDR.exe`를 실행합니다.

별도 설치가 필요하지 않은 포터블 구성입니다. 실행 파일만 복사하면 필요한 리소스가 누락될 수 있으므로 다음 구성을 유지해야 합니다.

```text
NDR/
├── NDR.exe
├── Colors/
├── Languages/
├── Skins/
├── Tools/
├── complete.wav
└── THIRD-PARTY-NOTICES.txt
```

Windows x64 환경을 대상으로 합니다. 암호화 폴더의 가상 드라이브 기능을 사용하려면 WinFsp 드라이버가 필요할 수 있으며, 기본 패키지는 필요한 경우 드라이버 설치를 안내합니다.

## 자동 업데이트

시작 시 업데이트 확인 옵션이 활성화되어 있으면 공식 GitHub Release의 빌드 번호를 확인합니다. 도움말 메뉴에서도 수동으로 업데이트를 확인할 수 있습니다.

사용자가 업데이트를 승인하면 전체 ZIP을 다운로드하고 크기 및 게시된 SHA-256을 확인합니다. NDR 종료 후 패키지 파일을 교체하고 다시 실행하며, `settings.json`과 개인 파일은 유지합니다. 실패 내역은 `update.log`에 기록됩니다. 기존 파일은 임시 업데이트 영역에 백업됩니다.

공식 배포는 `build-N` 형식의 증가하는 빌드 번호를 사용합니다. 로컬 개발 빌드 번호는 0입니다. 기존의 사용자 지정 HTTPS 업데이트 매니페스트 설정도 유지합니다.

## 암호화 폴더 (실험 기능)

폴더 메뉴의 **암호화 폴더 만들기(Ctrl+K)** 를 통해 AES-GCM v3 형식의 단일 `.ndr` 컨테이너를 만들 수 있습니다. 잠금을 해제하면 WinFsp 가상 드라이브를 통해 일반 Windows 프로그램으로 파일을 열거나 편집할 수 있습니다.

- 암호화 폴더 간 복사(F3) 및 이동(F4): 평문 임시 폴더 없이 전송하며, 이동은 목적지 커밋 이후 원본 삭제를 수행합니다.
- 대형 파일은 8MiB 인증 청크를 사용합니다. 전송 진행률 및 취소를 지원합니다.
- 세션 잠금 정책을 설정할 수 있으며, 외부 프로그램에서 열린 파일이나 저장되지 않은 변경이 있으면 종료 전 확인합니다.
- v1·v2 컨테이너는 생성에 사용한 버전이 필요합니다.

**주의:** 독립적인 보안 감사를 완료한 기능이 아닙니다. 중요 데이터는 별도로 백업하고, 외부 프로그램의 캐시·백업·복구 파일에 평문이 남을 수 있다는 점에 유의하세요.

자세한 내용은 [암호화 폴더 기술 문서](docs/ENCRYPTED_VAULT.md)를 참고하세요.

## 테마 및 언어

기본 테마는 GitHub이며 Nexus 파일 목록 색상표를 사용합니다. Nexus(기존 Black)와 Classic 테마도 제공하고, 과거 Cyan 설정은 GitHub 테마로 전환됩니다.

언어 메뉴 또는 설정창에서 40개 언어를 선택할 수 있습니다. 중국어 간체·번체, 브라질·포르투갈 포르투갈어는 각각 구분됩니다. 번역이 누락된 문구는 영어로 표시될 수 있으며 OS 오류 메시지와 외부 도구 출력은 원래 언어로 표시될 수 있습니다.

번역 파일은 `Resources/Languages/`에 UTF-8 형식으로 저장합니다. 개발 시 `tools/ndr_locale_catalog.py`를 사용하여 카탈로그를 검사할 수 있습니다.

## 개발 환경 및 빌드

필요 환경: Windows, Visual Studio C++ Build Tools, 안정 버전 Rust MSVC(x86_64-pc-windows-msvc), Strawberry Perl(OpenSSL 빌드용).

저장소 루트에서 PowerShell로 실행합니다.

```powershell
$env:NDR_RESOURCE_DIR = (Resolve-Path Resources).Path
cargo test --release --locked
cargo build --release --locked
./scripts/package-ci.ps1 -OutputDir target/ci-release
```

전체 포터블 ZIP 및 빌드 매니페스트는 `target/ci-release`에 생성됩니다. 개발용 레이아웃 및 메모리 검수 기능은 공식 실행 파일에 포함하지 않습니다.

### GitHub Actions 배포

[Windows build and release](.github/workflows/windows-release.yml) 워크플로는 수동 실행 방식입니다. 단순 푸시나 Pull Request만으로 빌드가 자동 시작되지는 않습니다.

Actions에서 **Run workflow**를 실행하거나 GitHub CLI를 사용합니다.

```powershell
gh workflow run windows-release.yml --ref main -f publish_release=true -f layout_audit=true
```

main 브랜치에서 테스트 및 패키징을 통과하면 `build-N` 릴리즈를 생성합니다. 기본 게시 옵션은 활성화되어 있습니다. 배포 자산은 다음 세 가지입니다.

| 파일 | 용도 |
| --- | --- |
| `NDR-windows-x64.zip` | 전체 실행 패키지 |
| `SHA256SUMS.txt` | 파일 무결성 확인 |
| `build-manifest.json` | 빌드 번호, 커밋, 파일 크기와 해시 |

동일 실행을 재시도할 때는 커밋이 일치하는 기존 릴리즈를 갱신합니다. 게시된 파일을 다시 다운로드해 SHA-256을 비교합니다. 검증 전용 빌드는 `publish_release=false`로 실행할 수 있습니다.

### 로컬 개발 설치

개발 환경에서만 다음 스크립트를 사용합니다.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-and-deploy-local.ps1
```

이 스크립트는 검수·최적화 빌드 후 지정된 로컬 개발 및 설치 경로에 동일한 EXE를 배치합니다. 기존 설정과 리소스를 보존하며 이전 EXE를 백업합니다. 대상 프로그램이 실행 중이면 설치를 중단합니다. 정확히 동일한 소스를 이미 검수한 경우에만 `-SkipTests`를 사용하세요. 일반 사용자는 GitHub의 전체 ZIP을 사용하면 됩니다.

## 구현 및 감사의 말

- Rust, egui/eframe(Glow) 기반으로 개발합니다. 현재 설정창은 Slint 의존성 없이 동작합니다.
- NexusFile(Xiles)의 키보드 중심 조작과 두 패널 구성을 참고했습니다. 기존 사용자 툴바 XML 및 일부 단축키·설정 파일의 호환성을 유지합니다. NexusFile 프로그램 자체는 포함하지 않습니다.
- 리소스 및 서드파티 라이선스는 `Resources/`와 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)에 정리되어 있습니다. 7zip+ 원본 참조는 [SOURCE.txt](Resources/Tools/7zip/SOURCE.txt)에서 확인할 수 있습니다.
- 과거 Slint 1.19.1을 사용한 릴리즈의 [라이선스](docs/SLINT-ROYALTY-FREE-LICENSE.md) 및 기존 표시 [![Made with Slint](docs/MadeWithSlint-logo-whitebg.png)](https://slint.dev/)는 보존합니다. 현재 빌드에 Slint가 포함된다는 의미는 아닙니다.
