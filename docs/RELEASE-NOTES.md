# Voice App v0.1.0-alpha.7 — Linux experimental

**Monstro** e **Locução** ganharam retratos próprios na biblioteca de vozes.
Quem já escolheu uma imagem pessoal continua a vê-la. Para voltar ao desenho
incluído no aplicativo, abra **Imagem** no cartão da voz e escolha
**Restaurar imagem padrão**.

O pacote inclui 12 vozes embutidas e 18 receitas com retratos. As miniaturas
dos dois novos desenhos são derivadas de SVGs e acompanham o executável para
uso offline.

## Instalação

Baixe o pacote Linux x86_64 e `SHA256SUMS.txt` na mesma pasta. Confira o
download com `sha256sum -c SHA256SUMS.txt`, extraia o arquivo e execute
`./voice-app`. O arquivo `RUNNING.txt` descreve as dependências de PipeWire e
da interface gráfica. O script `bash scripts/install-desktop-shortcut.sh`
instala o atalho do KDE a partir da pasta extraída.

## Validação

Os testes da interface exercitam o carregamento dos retratos e a preferência
por uma imagem pessoal. A CI de release também verifica a biblioteca, as
dependências, o processamento offline e o grafo PipeWire isolado.

A aceitação de áudio com hardware e a meta de 80 ms para pitch continuam em
aberto. As medições e os testes dos atalhos e da bandeja do KDE estão nas
[notas da Linux alpha.6](https://github.com/aaronmlf/voice-app/releases/tag/v0.1.0-alpha.6).
