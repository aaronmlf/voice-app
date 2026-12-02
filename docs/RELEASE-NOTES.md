# Voice App v0.1.0-alpha.8 — Linux experimental

No KDE/Wayland, abra **Opções** em uma voz ou **⋮** em um som e escolha
**Adicionar atalho individual**. Ative os atalhos em **Configurações →
Atalhos globais** e atribua as teclas no diálogo do KDE. Elas funcionam
também com o Voice App minimizado.

- **Segurar para usar esta voz** aplica a voz até soltar a tecla.
- **Segurar para repetir** repete o som enquanto você segura sua tecla.
- **Tocar / pausar** permite iniciar pelo cartão, pausar pelo atalho e
  retomar do mesmo ponto por qualquer um dos dois.
- **Silenciar microfone durante o som** silencia a voz enquanto algum clipe
  marcado toca na chamada. Depois volta a valer o mute manual.
- **Parar os outros sons** encerra os outros clipes ativos da chamada
  quando o clipe marcado inicia ou retoma. A pré-escuta continua nos fones.

O catálogo distribuído contém 12 vozes embutidas e 18 receitas com retratos.
As preferências por clipe ficam na biblioteca local.

## Instalação e alcance dos testes

Baixe o pacote para Linux x86_64 e o arquivo `SHA256SUMS.txt` na mesma
pasta. Execute `sha256sum -c SHA256SUMS.txt`, extraia o pacote e abra
`./voice-app`. Para instalar a entrada do menu KDE a partir da pasta extraída,
use `bash scripts/install-desktop-shortcut.sh`.

No ensaio de desenvolvimento com KDE/Wayland e PipeWire privados, um
atalho com a janela minimizada encerrou clipes de dois painéis e preservou
a pré-escuta. Em outro teste, o áudio retomou a nota intermediária após
uma pausa maior que a duração do clipe. Os testes usaram sinais sintéticos.
A meta de 80 ms de latência física com pitch continua aberta.

## Histórico

### Voice App v0.1.0-alpha.7 — Linux experimental

**Monstro** e **Locução** ganharam retratos próprios na biblioteca de vozes.
Quem já escolheu uma imagem pessoal continua a vê-la. Para voltar ao desenho
incluído no aplicativo, abra **Imagem** no cartão da voz e escolha
**Restaurar imagem padrão**.

O pacote inclui 12 vozes embutidas e 18 receitas com retratos. As miniaturas
dos dois novos desenhos são derivadas de SVGs e acompanham o executável para
uso offline.

#### Instalação

Baixe o pacote Linux x86_64 e `SHA256SUMS.txt` na mesma pasta. Confira o
download com `sha256sum -c SHA256SUMS.txt`, extraia o arquivo e execute
`./voice-app`. O arquivo `RUNNING.txt` descreve as dependências de PipeWire e
da interface gráfica. O script `bash scripts/install-desktop-shortcut.sh`
instala o atalho do KDE a partir da pasta extraída.

#### Validação

Os testes da interface exercitam o carregamento dos retratos e a preferência
por uma imagem pessoal. A CI de release também verifica a biblioteca, as
dependências, o processamento offline e o grafo PipeWire isolado.

A aceitação de áudio com hardware e a meta de 80 ms para pitch continuam em
aberto. As medições e os testes dos atalhos e da bandeja do KDE estão nas
[notas da Linux alpha.6](https://github.com/aaronmlf/voice-app/releases/tag/v0.1.0-alpha.6).
