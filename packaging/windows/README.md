# Voice App windows-v0.1.0-alpha.7 — Windows experimental

Abra **⋮** no cartão de um som para escolher o que acontece ao tocá-lo.

- **Silenciar microfone durante o som** mantém a voz silenciada enquanto
  algum clipe marcado toca na chamada. Ao terminar ou parar o último, volta
  a valer sua escolha de mute manual.
- **Parar os outros sons** encerra os outros clipes ativos da chamada quando
  o clipe marcado começa. A pré-escuta continua nos fones. Pré-escutar esse
  clipe também preserva os sons em andamento na chamada.

As preferências ficam na biblioteca local e começam desmarcadas para os sons
existentes. O catálogo inclui 12 vozes embutidas e 18 receitas com retratos.
Os atalhos globais pelo portal KDE, os modos de segurar a tecla e a opção
**Tocar / pausar** no cartão pertencem à interface Linux.

## Instalação e áudio

Confira o ZIP com `Get-FileHash -Algorithm SHA256` e compare o resultado
com `SHA256SUMS.txt`. Extraia o pacote e abra `voice-app.exe`.
O pacote x64 tem como alvo Windows 10/11 e os executáveis são experimentais
e sem assinatura.

Para enviar o áudio ao Discord ou a um gravador, instale o VB-CABLE base
x64 separadamente. No Voice App, selecione **CABLE Input** como saída virtual.
No aplicativo de destino, escolha **CABLE Output** como entrada. A pré-escuta
usa os fones físicos selecionados no Voice App. [VB-CABLE oficial](https://vb-audio.com/Cable/)

A aceitação dos novos controles em chamada ou gravação com microfone físico
e VB-CABLE instalado no Windows permanece pendente. A cobertura do Wine se
limita aos comandos offline e ao comportamento de segurança.

## Notas das versões anteriores

### Voice App windows-v0.1.0-alpha.6 — Windows experimental

**Monster** and **Broadcast** (Monstro and Locução) have new default portraits.
Existing personal pictures keep their place. Choose **Imagem → Restaurar imagem
padrão** on either voice to bring back its bundled portrait. Both thumbnails are
embedded in the GUI for offline use.

This build also includes the shared Soundboard panel-switching, mute and WAV
recording fixes previously shipped in the Linux alpha.6 release.

This Windows x64 preview includes the bundled SQLite 3.54.1 security update
from [issue #7](https://github.com/aaronmlf/voice-app/issues/7), addressing
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html).
The library schema is preserved. A regression test opens a synthetic
library written with the previous schema. The shared file picker uses rfd
0.17.2. Native file dialogs still need acceptance testing on Windows.

Native Windows x86_64/MSVC preview with a traditional 20-band vocoder and granular
Stylized/experimental Natural modes. The Laboratory has 13 reorderable blocks,
per-effect intensity and both voices of a blend through the same GUI/CLI/MCP API.
Legacy 11/12-position order/intensity arrays migrate preserving relative order.
The new effects start disabled in existing voices.

The package includes **30 voices**. The 12 built-in presets are joined by
18 recipes with portraits. Use the image menu on any voice to replace or
restore its portrait. Personal changes and recordings stay in the local
library. Licensed default denoising weights remain a documented dependency.
The core works offline without login. Back up the local library/presets before
updating: new effect fields/positions are not qualified for downgrade.

## Install and route through VB-CABLE

Check the ZIP against `SHA256SUMS.txt`, extract it into a writable folder and
run `voice-app.exe`. Windows 10/11 x64 are intended targets; the executables
are unsigned. The ZIP does not bundle/install a virtual microphone driver.

Obtain base Windows x64 VB-CABLE from the
[official VB-Audio site](https://vb-audio.com/Cable/), following the vendor's
installation instructions and license. It is separate from the application's
MIT/Apache-2.0 terms. The first-party driver/signing project remains cancelled.

1. In Voice App Settings, select the physical microphone and headphones.
2. Explicitly select **CABLE Input** as the virtual-microphone playback
   destination and apply/reconnect. It receives processed voice and soundboard.
3. In Discord or Audacity/Tenacity, select **CABLE Output** as the recording input.
   Keep destination playback on physical headphones.

Ouvir-me, its volume and preview stay on the physical headphones; they do not
enable/control cable transmission. A saved missing cable is not automatically
replaced. No system audio default is changed. Monitoring starts off in a fresh
library. Desktop capture is a separate explicit route and may include call audio.
The application does not create endpoints or install a driver/service.

If VCRUNTIME/MSVCP is missing, use the
[Microsoft Visual C++ v14 x64 Redistributable](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist).
It is not bundled. For checksum verification in PowerShell:

```powershell
Get-FileHash .\voice-app-0.1.0-x86_64-pc-windows-msvc.zip -Algorithm SHA256
Get-Content .\SHA256SUMS.txt
```

Compare all 64 hexadecimal digits. Use `voice-cli.exe --help` for offline
processing/engine commands. Optional developer smoke helpers are included under
`scripts/`; they use temporary synthetic libraries and do not qualify real audio.

## Evidence and limitations

The [Windows CI for issue #7](https://github.com/aaronmlf/voice-app/actions/runs/43282711401)
passed the Windows Server 2022 tests, dependency and package checks, offline
DSP and library tests, CLI/IPC/MCP checks, and a short software-rendered GUI
smoke with audio disabled. The release workflow repeats the gates on the
exact source commit and checks the 30 catalog IDs in a fresh library.

Wine passed CLI help, version and offline tone generation, then verified the exact secure refusal
`voice-cli: private path must have a protected DACL`. The result was
`unsupported_security_environment`: **Wine GUI, IPC and compatibility remain
unqualified.** No access-control check was weakened.

Historical synthetic VM reception is documented separately; it does not qualify
this version's live microphone/new effects. Installed VB-CABLE, Windows 10/11
hardware, Discord/Audacity/Tenacity, reconnection, perceived clarity and prolonged
active audio remain separate acceptance gates.

Natural limits effective pitch to ±4 semitones and grains to 40 ms. Its default
48 kHz buffering is 962 frames/20.04 ms, before devices/driver/application buffers.
Pitch/formant adds 88 ms and denoise 20 ms. Combinations can exceed the open 80 ms
physical-latency target. No end-to-end Windows latency is claimed.

Four grains and history/alignment buffers are prepared outside callbacks with
bounded work. This is not a new long-session memory/stability pass. The previous
four-hour attempt failed and was abandoned. This release remains experimental,
without beta qualification. Soundboard stays after DSP with clip removal;
monitoring/preview remain separate.

See `docs/WINDOWS.md`, `docs/VALIDATION.md`, `docs/VOCODER.md` and
`docs/GRANULAR.md`. Retain `LICENSE-MIT`, `LICENSE-APACHE`,
`THIRD_PARTY_LICENSES*`, `THIRD_PARTY_SOURCES/` and `SOURCE-NOTICE.txt`.
Third-party fonts, DSP, default denoising weights and decoder sources retain
their own licenses.
