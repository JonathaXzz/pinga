# Pinga by jmxzvk

**GTA VI (build do Xbox Series) no PC, feito para placas AMD.** O Pinga é um launcher e um motor
próprios, a partir do [Sherex AMD](README-SHEREX.md) 1.15.28 e do motor da VODKA 0.7.0, que vêm do larp.
Foi ajustado e testado numa **RX 6800 XT 16 GB**, com Ryzen, 16 GB de RAM, Windows 10 e saída 1080p.

**Este repositório não tem nenhum arquivo do jogo** (nem código, nem dados, nem saves, nem caches).
Use a sua própria cópia.

## Versão atual: 1.4.5

| Área | O que tem |
|---|---|
| Frame gen | Intel XeSS 2x pelo swap chain da Intel ou AMD FSR 2x pelo swap chain nativo da AMD. Troca na hora pelo F10 e dá para desligar. Pacing do vodka-rdna 1.4.0. |
| Upscaler | FSR 4 / FSR 3.1 / DittoSR, trocando na hora no F10 ("Upscaler do FSR"). Nativo (Native AA) também no perfil Series S. |
| Limite de FPS | 20 / 30 / 40 / 60 / 120 / sem limite |
| Launcher | Horas jogadas e última sessão. "Minhas configs" (salva as opções do F10 para voltar depois de testar um preset). Quadros reais e na tela com FG. |
| Ray tracing | Instâncias com matriz Inf/NaN ficam fora do TLAS (sem caixas não finitas no hardware AMD). |
| Memória | Piso suave do working set (o Windows tira RAM dos outros programas antes do jogo). |

Medido numa RX 6800 XT, perfil Series S, FSR Ultra Qualidade + XeSS FG 2x, 1080p:
~31 a 37 fps reais e ~62 a 73 na tela, sem intervalo acima de 50 ms na sessão de referência.

O que mudou em cada versão está nos `LEIA-ME-1.4.x.txt` do pacote.

## Como usar

1. Baixe o `Pinga-1.4.5-win64.zip` em Releases.
2. Extraia a pasta dentro da pasta do jogo, onde está o `game_scarlett_master.exe`.
3. Abra o `Pinga.exe`.

O primeiro Play prepara os shaders, uma vez só. No jogo:
- **F10**: menu de configurações;
- **F9**: painel de desempenho.

## Compilar

- Rust 1.98.1 (`rust-toolchain.toml`), Visual Studio Build Tools (MSVC) e o DXC do Windows SDK.
- Motor:
  - `cargo build --release --locked -p larp` gera o `vodka.exe`;
  - use `RUSTFLAGS=-C target-cpu=x86-64-v3`.
- Launcher:
  - em `launcher`, rode `npm ci`, depois `npx vite build`;
  - em `launcher/src-tauri`, rode `cargo build --release --locked`; ele gera o `pinga.exe`.

## Licença e créditos

GPL-3.0 (`LICENSE`), como o Sherex AMD, a VODKA e o larp.

Créditos:
- larp e o canal AMD do larp;
- VODKA (skuza-oss);
- Sherex AMD;
- vodka-rdna (VGLALALA);
- larp-amd (StivenLVDK);
- Clancy;
- DittoSR (Vancete, MIT).

Bibliotecas de terceiros:
- AMD FidelityFX (MIT);
- Intel XeSS (Intel Simplified Software License);
- DirectX Agility SDK (Microsoft);
- SDL3 (zlib).
