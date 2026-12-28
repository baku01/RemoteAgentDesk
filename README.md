<div align="center">

<img src="packaging/macos/AppIcon512.png" alt="Ícone do RemoteAgentDesk" width="128" height="128">

# RemoteAgentDesk

**Acesso remoto por ID, como o AnyDesk, mas operado por uma IA.**<br>
Você conversa com o Claude ou com um modelo da OpenAI na sua máquina, e a IA lê, edita e executa comandos na máquina remota.

[![CI/CD](https://github.com/baku01/RemoteAgentDesk/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/baku01/RemoteAgentDesk/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/baku01/RemoteAgentDesk?label=release&color=d97757)](https://github.com/baku01/RemoteAgentDesk/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/baku01/RemoteAgentDesk/total?color=d97757)](https://github.com/baku01/RemoteAgentDesk/releases)
![Plataformas](https://img.shields.io/badge/plataformas-macOS%20%7C%20Windows-555)
![Rust](https://img.shields.io/badge/Rust-GPUI-b7410e?logo=rust)
![Claude Code](https://img.shields.io/badge/Claude%20Code-CLI-d97757)
[![Licença MIT](https://img.shields.io/badge/licen%C3%A7a-MIT-blue)](Cargo.toml)

[Instalação](#instalação) · [Primeiros passos](#primeiros-passos) · [Como funciona](#como-funciona) · [Recursos](#recursos-em-detalhe) · [Configuração](#configuração) · [Desenvolvimento](#desenvolvimento)

</div>

## Visão geral

O RemoteAgentDesk liga dois computadores pelo ID, como o AnyDesk, mas não transmite vídeo. Quem
controla conversa com uma **IA a partir da própria máquina**, e cada ferramenta que ela usa
(ler, editar, buscar, rodar comandos, mexer em planilhas e documentos e usar a tela)
**executa no computador remoto**. A pessoa do outro lado só clica em **Aceitar**, acompanha tudo ao
vivo e pode encerrar quando quiser.

- **Conexão por ID de 9 dígitos**, direta e criptografada (QUIC), sem servidor intermediário.
- **Claude Code CLI** com a sua conta do Claude, **Codex CLI** com a sua conta ChatGPT (experimental),
  ou a **API da Anthropic** ou a **API da OpenAI** com a sua chave.
- **Interface nativa em Rust** ([GPUI](https://gpui.rs)): thread da conversa, editor com os arquivos
  remotos, árvore de arquivos e terminal remoto interativo.
- **Aceite em um clique**, que já inclui arquivos, comandos e tela, e registro de atividade ao vivo.
  **Modos de acesso** mais restritos ficam à escolha de quem controla.
- **Office sem Office:** lê e altera `.xlsx` e `.docx` e lê PDF direto no host.
- **Controle da tela**, por acessibilidade (UI Automation e AX), com capturas só quando
  necessário.
- **Transferência de arquivos**, **conversas salvas** que podem ser retomadas e **atualização
  automática**.

## Instalação

**Já usa o RemoteClaudeDesk?** A atualização para o RemoteAgentDesk mantém seu histórico e
suas configurações. Quem usa a v0.1.2 ou posterior mantém o ID. Quem vem da v0.1.0 ou da
v0.1.1 recebe um novo ID. Para se conectarem, os dois computadores precisam da v0.1.13 ou
posterior. Se algum estiver numa versão anterior, atualize pelo próprio app nesse computador.

No macOS, um app instalado como `RemoteClaudeDesk.app` passa a se chamar `RemoteAgentDesk.app`
sozinho ao abrir, se a pasta permitir e não houver outro com esse nome nem outra janela do app
aberta. Atalho, script ou item de início com o caminho antigo precisa ser refeito. No Windows, você
pode manter o nome antigo do `.exe`: renomeá-lo ou movê-lo pode exigir nova autorização do firewall.

Baixe o `.zip` da sua plataforma na [última release](https://github.com/baku01/RemoteAgentDesk/releases/latest).

| Plataforma | Arquivo | Como instalar |
|---|---|---|
| macOS (Apple Silicon) | `RemoteAgentDesk-<versão>-macos-apple-silicon.zip` | Descompacte e mova `RemoteAgentDesk.app` para Aplicativos. Na primeira vez, clique com o botão direito → **Abrir**. |
| macOS (Intel) | `RemoteAgentDesk-<versão>-macos-intel.zip` | Igual ao anterior. |
| Windows (x64) | `RemoteAgentDesk-<versão>-windows-x64.zip` | Descompacte e rode `RemoteAgentDesk.exe`. O SmartScreen pode pedir "Executar assim mesmo". |

O app do macOS é assinado com um certificado próprio do projeto
(`packaging/macos/release-cert.pem`) e não é notarizado pela Apple.

### Requisitos

**No computador que controla**, um destes:

- **Claude Code CLI** (recomendado), instalado e com login feito:

  ```sh
  curl -fsSL https://claude.ai/install.sh | bash    # ou: npm install -g @anthropic-ai/claude-code
  claude                                            # entre na sua conta (/login) e saia
  ```

  O app procura o `claude` no `PATH` do seu shell de login e nos locais dos instaladores
  (`~/.local/bin`, `~/.claude/local`, Homebrew, npm). Num lugar incomum, informe o caminho em
  `RCD_CLAUDE_PATH`.
- **Uma chave da API da Anthropic** ([console.anthropic.com](https://console.anthropic.com)),
  cobrada por token.
- **Codex CLI** 0.180.0 ou mais novo, com uma conta ChatGPT (experimental):

  ```sh
  npm install -g @openai/codex    # ou veja developers.openai.com/codex/cli
  ```

  Não precisa entrar na conta pelo terminal: escolha **Codex CLI** no app e clique em **Entrar com o
  ChatGPT**. O app procura o `codex` no `PATH` do seu shell de login e nos locais dos instaladores. Num
  lugar incomum, informe o caminho em `RCD_CODEX_PATH`.
- **Uma chave da API da OpenAI** ([platform.openai.com/api-keys](https://platform.openai.com/api-keys)),
  cobrada por token na conta da chave. A assinatura do ChatGPT não cobre esse uso.

**No computador remoto:** só o RemoteAgentDesk aberto. Ele não precisa de IA instalada, conta,
Office ou Python.

**Permissões do sistema**, pedidas ao abrir o app. O que faltar aparece na tela inicial, com
instruções ou um botão para solicitar a permissão. Nenhuma é exigida para aceitar uma conexão.

- **macOS:** Rede Local e as pastas Mesa, Documentos e Transferências. Para o controle da tela,
  também Acessibilidade e Gravação de Tela (o botão "Permitir" do cartão abre os pedidos; reabra o
  app depois de ativar). O macOS não deixa dispensá-las: sem elas a sessão começa e o resto funciona,
  e quem controla vê na conversa qual permissão falta quando a IA tenta usar a tela.
- **Windows:** a regra de entrada no firewall pede confirmação de administrador e libera UDP para
  o app em todas as redes, inclusive públicas. Se regras locais bloquearem toda a
  entrada de UDP do app, o mesmo pedido remove só essas regras. Bloqueios restritos (por endereço,
  serviço, interface ou porta) ficam como estão; se um deles impedir a conexão, o cartão avisa, e a
  regra precisa ser ajustada no Windows. O controle da tela não pede permissão extra.

## Primeiros passos

1. **No computador remoto**, abra o app e informe o **ID de 9 dígitos** da tela inicial a quem vai
   acessar.
2. **No seu computador**, escolha o serviço de IA na tela inicial: **Claude Code CLI**, **API da
   Anthropic**, **Codex CLI** ou **API da OpenAI**. O cartão deve mostrar "Claude Code *x.y.z* pronto",
   "Codex CLI *x.y.z* pronto" ou, com uma API, "chave aceita".
3. Digite o ID em **Conectar a outro computador** e clique em **Conectar**.
4. **No remoto**, a pessoa clica em **Aceitar**. Não há mais nada a marcar, conferir ou confirmar: o
   aceite vale para arquivos, comandos, tela, mouse e teclado, até a sessão ser encerrada.
5. **Converse com a IA.** Peça, por exemplo, "liste os arquivos grandes da pasta Downloads" ou
   "corrija a fórmula da coluna C de vendas.xlsx". Cada ferramenta aparece na thread com o
   resultado, e o host vê tudo no registro de atividade.
6. Escolha **modelo** e **esforço** na barra abaixo do campo de mensagem. O **modo de acesso** começa
   em **Acesso total**; mude só se quiser limitar a IA. A escolha vale até você mudar de novo ou
   fechar o app. O remoto pode **Encerrar** a sessão a qualquer momento.

**Parar** interrompe o turno e, com os dois lados atualizados, pede ao host que interrompa também
a operação em andamento. Mudanças já feitas permanecem e processos externos podem continuar.

## Como funciona

```mermaid
flowchart TB
    subgraph Sua["Seu computador (controlador)"]
        APP["RemoteAgentDesk"] <-->|"stream-json (stdin/stdout)<br>ferramentas via MCP"| CLI["Claude Code CLI<br>(claude -p)"]
        APP <-.->|"ou JSON-RPC (stdin/stdout)"| CODEX["Codex CLI<br>(codex app-server)"]
        APP -.->|"ou HTTPS"| API["API da Anthropic<br>ou API da OpenAI"]
    end
    subgraph Remota["Computador remoto (host)"]
        HOST["RemoteAgentDesk"] --> FS["Arquivos, comandos, Office e tela"]
    end
    APP <-->|"QUIC direto e criptografado (UDP 47800)"| HOST
    APP -.->|"só endereços"| DHT["DHT pública do BitTorrent"]
    HOST -.->|"só endereços"| DHT
```

1. **O host mostra um ID de 9 dígitos.** O ID vem de uma chave Ed25519 gerada uma vez e guardada na
   pasta de configuração do usuário, então só quem tem a chave responde por ele.
2. **O controlador digita só o ID**, sem endereço, e o app tenta todos os caminhos ao mesmo tempo:
   - rede local e IPv6 direto;
   - *hole punching* IPv4: os dois descobrem o endereço público por STUN e se encontram na DHT;
   - porta aberta no roteador (UPnP, PCP, NAT-PMP);
   - se um dos NATs for simétrico, o "paradoxo do aniversário".

   Os caminhos que respondem nos dois sentidos disputam a conexão, e fica o primeiro que a completa;
   um caminho que trava não segura os outros. Os endereços da última sessão são tentados na hora
   (`known_addresses.json`), então reconectar não espera a busca, nem em outra sub-rede.
3. **O host decide, uma vez.** Ele vê **Recusar / Aceitar** com o nome de quem pede, o tipo de caminho
   e o que o aceite permite. Nada roda antes do aceite, e depois dele o app não pede mais nada. O foco
   inicial é **Recusar**. Para que ninguém aceite sem querer, digitar devolve o foco a **Recusar**, e
   Tab, Enter e espaço só valem 1 segundo depois da última tecla digitada. Um **código** aparece igual
   nas duas telas, para quem quiser comparar.
4. **A IA trabalha.** A conversa roda no controlador, e cada ferramenta que a IA chama (`read`, `write`,
   `edit`, `bash`, `list`, `grep`, `glob`, as de Office e as de tela) executa no host. O host vê
   tudo ao vivo e pode **encerrar a sessão** a qualquer momento.

### Onde a IA roda

Você escolhe entre quatro serviços, na tela inicial ou no menu abaixo do campo de mensagem. A escolha
vale a partir da próxima mensagem. Cada mensagem vai só para o serviço escolhido: se ele não estiver
disponível, o app mostra o motivo e não envia nada a outro.

Trocar de serviço no meio de uma conversa a continua em uma **cópia**, sem perguntar. O novo serviço
recebe o texto anterior, sem as imagens, e a conversa original fica salva como estava. Entre o Claude
Code CLI e a API da Anthropic a cópia guarda todas as mensagens: a API recebe todas, com as imagens, e
o CLI recebe em texto só a parte mais recente, o que o app avisa.

**Claude Code CLI** (padrão) usa o `claude` instalado no seu computador, com o login ou provedor
configurado no CLI. A integração segue a do Claude Agent SDK e do T3 Code:

- **Processo:** o app inicia `claude -p` no modo `stream-json`, com um processo por conversa.
- **Ferramentas:** o app as oferece como um **servidor MCP dentro do próprio processo**. O CLI
  envia `tools/list` e `tools/call` como mensagens de controle, e o app executa cada chamada no
  host.
- **O que fica desligado:** as ferramentas próprias do CLI, os servidores MCP, as configurações, o
  CLAUDE.md e as skills do seu computador. Tudo isso descreve a sua máquina, não a remota.
- **Streaming:** texto, raciocínio e consumo chegam à thread enquanto o modelo escreve.
- **Sessão:** o CLI guarda a conversa numa sessão própria. O ID dessa sessão é salvo com a
  conversa, então **Retomar** continua de onde parou. Uma conversa de versão anterior continua numa
  ramificação (`--fork-session`), e a sessão original fica como estava. Até a primeira resposta
  completa ali, vai junto o texto recente da conversa, que pode ter mensagens que a sessão não tem.
- **Parar** encerra o processo. A próxima mensagem tenta continuar a mesma sessão (`--resume`).

O CLI deixa de herdar `ANTHROPIC_API_KEY`, `ANTHROPIC_PROFILE`, `CLAUDE_CODE_OAUTH_TOKEN`,
`CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` e `CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR`. Só herda
`ANTHROPIC_AUTH_TOKEN` e `ANTHROPIC_CUSTOM_HEADERS` se `ANTHROPIC_BASE_URL` usar HTTP(S) com host diferente de
`api.anthropic.com`. Credenciais específicas de Bedrock, Vertex e Foundry continuam valendo, com cobrança pelo provedor.

**API da Anthropic** faz chamadas diretas à Messages API, cobradas por token na sua chave. A chave
fica só neste computador, em `claude.json` na pasta de configuração, com permissão de leitura só do
seu usuário. Para gastar menos, o app:

- pede *cache automático*: o histórico já enviado é relido a 10% do preço a cada pedido, enquanto a
  conversa não fica parada mais de 5 minutos;
- corta o texto dos resultados em 50 mil unidades UTF-16 (~12 mil tokens) e orienta o Claude a ler
  arquivos em partes;
- preserva as 3 imagens de ferramentas mais recentes. As antigas viram uma nota, em lotes de 5, para
  o cache se refazer uma vez por lote e não a cada captura;
- em falhas transitórias (429, 500, 502, 503, 504 ou 529), tenta de novo até 3 vezes.

**Codex CLI** (experimental) usa o `codex` instalado no seu computador, com a sua conta ChatGPT. O uso
conta nos limites do plano da conta, não numa chave de API.

- **Login próprio do app:** **Entrar com o ChatGPT** abre a página da OpenAI no navegador, e o app espera
  você terminar ou cancelar. O login fica com o Codex, em `codex/` na pasta de configuração do app, separado
  do seu `~/.codex`, que o app não lê nem altera. Quem recebe a conexão não faz nada.
- **Trocar de conta:** repete o login. A troca vale para a próxima mensagem de qualquer conversa, aberta ou
  retomada: ela continua na conta nova, que recebe o texto anterior, e uma linha avisa em qual conta está.
  Uma resposta em andamento não é interrompida: termina na conta anterior. O e-mail não é gravado na
  conversa, só um identificador da conta.
- **Processo:** o app inicia `codex app-server`. Ele não recebe do ambiente chaves de API nem configurações
  de outros serviços, só o que qualquer programa precisa e as variáveis de proxy e certificado.
- **Ferramentas:** a IA só vê as do RemoteAgentDesk, que executam no host. O app exige que o Codex confirme
  esse isolamento antes de enviar qualquer mensagem; sem a confirmação, nada é enviado. Se ele tentar agir no
  seu computador, o pedido é recusado e o turno termina.
- **Modelos e esforço:** a lista é a da sua conta e começa pelo modelo que o Codex recomenda, com o esforço
  padrão dele.
- **Sessão:** o Codex não guarda a conversa. Ao retomar, ou depois de **Parar**, ele recebe o texto
  mais recente da conversa salva, sem as imagens.

**API da OpenAI** faz chamadas diretas à Responses API, em `api.openai.com`.

- **Cobrança:** por token, na conta da chave, separada da assinatura do ChatGPT. O app mostra os
  tokens, não o preço. Cada pedido leva a conversa inteira, então conversas longas gastam mais, e em
  alguns modelos um pedido com mais de 272 mil tokens de entrada tem preço maior. Os resultados de
  ferramentas têm o mesmo corte de 50 mil unidades. Quando as imagens de ferramentas passam de 100 ou
  de 24 MB, as mais antigas viram uma nota, num lote só, e ficam até 25 ou 8 MB.
- **Chave:** cole-a na tela inicial. Ela fica no cofre do sistema (app Chaves no macOS, Gerenciador
  de Credenciais no Windows), nunca num arquivo do app. Se o cofre não estiver disponível, a chave
  vale só até fechar o app, e a tela inicial avisa. Sem chave salva, vale `OPENAI_API_KEY`.
- **Dados:** os pedidos usam `store: false`. O estado da conversa, com o raciocínio cifrado pela
  OpenAI, fica no seu computador e volta a cada pedido.
- **Modelos e esforço:** a lista mostra os modelos que o app conhece e que a sua chave acessa. O
  esforço começa em **padrão do modelo**, e alguns modelos aceitam `none`, sem raciocínio.
- **Falhas:** quando a API pede para esperar ou está sobrecarregada, o app tenta de novo até 2 vezes.

Nos quatro serviços:

- cada turno termina com uma linha de consumo: tokens de entrada (com a parte lida do cache), de
  saída e o total da conversa;
- cada resposta mostra quem respondeu, com o modelo;
- com o Claude, o esforço padrão é `medium`; com a OpenAI, é o do modelo. Com `high` ou mais, a IA
  pensa mais a cada pedido, e o raciocínio conta como saída.

## Recursos em detalhe

### Modos de acesso

Quem controla escolhe, no menu ao lado do campo de mensagem, o que a IA pode fazer, como nos
*harnesses* (Codex, opencode). O modo vai em cada pedido e **o host aplica**, porque só ele
resolve caminhos no próprio disco. Vale a partir da próxima ferramenta, mesmo no meio de um turno.
O app abre em **Acesso total**; os outros modos são uma escolha voluntária de quem controla. A escolha
vale enquanto o app estiver aberto, inclusive em outras conexões, e um modo mais restrito aparece num
selo na barra de título.

| Modo | Arquivos | `bash` |
|---|---|---|
| **Somente leitura** | lê e pesquisa; nada é alterado | macOS: roda no *sandbox* do sistema sem poder escrever. Windows: bloqueado |
| **Escrita na pasta** | altera só dentro da pasta da sessão e da pasta temporária; links e `..` são resolvidos antes | macOS: mesmo *sandbox*, escrevendo só nessas pastas. Windows: **não fica preso** (não há *sandbox* equivalente), e o menu avisa |
| **Acesso total** (padrão) | sem restrição | sem restrição |

O *sandbox* do macOS é o Seatbelt (`sandbox-exec`), o mesmo que o Codex usa. O perfil do shell do
usuário roda uma vez fora dele só para ler o `PATH`. Em "Somente leitura" as ações na tela
(`screen_act`) também são recusadas. O terminal interativo e o editor são da pessoa, não da
IA, e não passam pelo modo.

### Busca e documentos do Office

- `grep` e `glob`: busca em conteúdo e por nome com as bibliotecas do ripgrep, respeitando o
  `.gitignore`. Mais barato do que ler arquivos inteiros.
- `read` de um `.docx` ou `.pdf` devolve o texto (títulos como `#`, tabelas como `| a | b |`, páginas
  do PDF marcadas); de um `.xlsx`, as abas e as primeiras linhas.
- `xlsx_read`: abas com o intervalo usado, células de um intervalo com o endereço de cada uma
  (`C2: =B2*2 → 62`, fórmula e último valor calculado) ou as células que contêm um texto.
- `xlsx_write`: grava células por endereço (texto, número, verdadeiro/falso, fórmula ou vazio) e
  mantém o resto da planilha (formatação, outras abas). Cria o arquivo ou a aba se faltar. As
  fórmulas são calculadas quando o Excel ou o LibreOffice abrem o arquivo.
- `docx_write`: cria um documento, acrescenta parágrafos (nos estilos de título do próprio
  documento, inclusive os em português) ou troca um texto dentro de um parágrafo. Só o
  `word/document.xml` muda: tabelas, imagens e o resto do arquivo são copiados como estão.
- `todo`: uma lista de tarefas que a IA mantém em trabalhos longos e que aparece na conversa.

Nada disso precisa de Office ou Python no host. Gravações vão para um arquivo ao lado e são
renomeadas por cima, então uma falha nunca deixa meio arquivo.

### Imagens

A IA vê imagens de duas formas, as duas tratadas em Rust (`rcd_core::images`), sem outro
programa:

- **`read` de uma imagem** no host (PNG, JPEG, GIF, WebP, BMP ou TIFF, reconhecida pelo conteúdo e
  não pelo nome) devolve a própria imagem, com uma linha sobre ela (formato, tamanho, como foi
  enviada). Um arquivo com nome de imagem que não é uma (uma página de erro salva como `.png`) é
  explicado como tal.
- **Anexos na mensagem**: cole com ⌘V / Ctrl+V, arraste arquivos para o campo de mensagem ou use o
  botão de imagem. Até 20 por mensagem; vão antes do texto, como a documentação de visão recomenda.

A política é a do Claude Code: até 2000×2000 px e 3,75 MB (5 MB em base64), a imagem vai como
está, byte a byte. Maior que isso, é reduzida para caber (com a orientação EXIF aplicada) e
recodificada: JPEG continua JPEG, o resto vira PNG; ainda pesada, vira JPEG com qualidade 80, 60, 40
e 20, e por fim com 1000 px de largura. Depois, o que passar de 512 KB ganha a melhor qualidade JPEG
que caiba em 512 KB, achada em 5 passos. Os tokens de uma imagem dependem só dos pixels (cerca de
`⌈largura/28⌉ × ⌈altura/28⌉`), então isso reduz o envio sem mudar o custo. Quando o tamanho muda, a
IA recebe a nota `[Image: original WxH, displayed at wxh. Multiply coordinates by N…]` para
converter coordenadas.

### Baixar e enviar arquivos

Na árvore de arquivos, cada item mostra ao passar o mouse um botão para **baixar** (arquivo ou pasta
inteira) para a pasta Downloads deste computador, com um nome novo se já existir (`nome (1).ext`).
As pastas mostram também um botão para **enviar** arquivos para elas. Também dá para arrastar
arquivos e pastas do Finder ou do Explorer para uma pasta da árvore (soltos fora de uma pasta, vão
para a pasta da sessão), ou usar o botão de envio no topo da árvore.

Cada arquivo viaja num stream QUIC próprio, com os bytes como estão: a IA e o terminal não
esperam atrás de um arquivo grande, e até 4 arquivos de uma pasta vão ao mesmo tempo. Os dois lados
gravam num arquivo oculto ao lado e só o renomeiam no fim, então um envio cancelado ou interrompido
não deixa meio arquivo com o nome certo. Envios obedecem ao modo de acesso, como as gravações da
IA; o host vê cada arquivo no registro de atividade, e encerrar a sessão interrompe tudo. O
progresso aparece embaixo da árvore, com botão de cancelar; um download concluído abre a pasta ao
clicar.

### Conversas salvas

Toda conversa é salva ao fim de cada turno, mesmo interrompido ou com erro, em
`sessions/<id>/` na pasta de configuração: `session.json` (título, computador, datas, serviço,
tokens) e `snapshot-<revisão>.json` (as mensagens, com as imagens, e o estado próprio do serviço). Os
arquivos são gravados ao lado e renomeados por cima, com permissão só do seu usuário. Conversas de
versões anteriores (`messages.json`) continuam abrindo. Ao continuar uma delas, o app grava uma
conversa nova e mantém a antiga. Uma conversa grande demais para o arquivo (256 MB) é salva sem as
imagens de ferramentas mais antigas.

Se você voltar para uma versão anterior do app, as conversas salvas no formato novo não abrem nela.
Nada se perde: elas voltam ao atualizar. A chave da Anthropic continua valendo nas duas.

Na tela inicial, **Conversas salvas** lista as mais recentes. Clicar abre a conversa para leitura,
sem conexão; **Retomar** conecta ao computador dela e, depois de aceita, a IA continua de onde
parou, com o histórico salvo. Se o serviço escolhido for outro, ela continua em uma cópia. O Claude
Code CLI retoma a mesma sessão quando disponível. Sem ela, e sempre no Codex CLI, a IA recebe o contexto
recente em texto, sem as imagens.
Se a pasta de trabalho do computador remoto mudou, a próxima mensagem começa uma conversa nova. O
ícone de lixeira apaga a conversa.

### Controle da tela

O aceite já inclui a tela. A IA recebe três ferramentas a mais, para programas sem linha de
comando (instaladores, Office, ajustes):

- `screen_state`: lista as janelas abertas e os elementos numerados da janela em foco (botões, campos,
  caixas de seleção, menus, textos), lidos da árvore de acessibilidade (UI Automation no Windows,
  AX no macOS). É texto, normalmente algumas centenas de tokens.
- `screen_act`: várias ações numa chamada (abrir um programa, arquivo ou endereço, clicar, mover o
  mouse, digitar, teclas como `ctrl+s`, rolar, arrastar, trazer janela para a frente, esperar).
  `open` acha o programa pelo nome usual ("Excel", "Calculadora"; no Windows também pelo menu
  Iniciar, no macOS também pelo Spotlight) e espera a janela abrir. Um clique num **número de elemento** é feito pela própria
  acessibilidade (Invoke/Toggle/Select no Windows, `AXPress` no macOS), sem mexer no ponteiro; o
  mouse só entra quando o elemento não oferece essa ação ou quando o alvo é um ponto de uma captura.
  A resposta traz só o que mudou na janela.
- `screenshot`: captura reduzida para no máximo 1280×800 (cerca de 1.300 tokens), para o que a
  árvore não mostra; com `region`, um zoom em resolução cheia num trecho da última captura.

A janela do próprio RemoteAgentDesk nunca é listada. Enquanto o controle vale, o host vê um aviso
e o botão **"Retirar controle da tela"**, que desliga o recurso na hora (inclusive no meio de uma
sequência de ações) sem encerrar a sessão. O pedido de administrador do Windows (UAC) e a tela
bloqueada não podem ser controlados: quem está no host precisa clicar.

Com os dois lados atualizados, a janela do controlador reflete a retirada da tela e a IA
deixa de receber essas ferramentas no turno seguinte.

A leitura das janelas segue o [Windows-MCP](https://github.com/CursorTouch/Windows-MCP) e o
[MacosUseSDK](https://github.com/mediar-ai/MacosUseSDK); as ações por elemento e as respostas só
com o que mudou seguem o [cua-driver](https://github.com/trycua/cua); a redução das capturas segue
o computer-use-demo da Anthropic. Todos MIT; os trechos adaptados citam a origem no código.

## Segurança e privacidade

**Sem relay.** Os dados da sessão só andam diretamente entre os dois computadores, por QUIC (TLS 1.3
com as chaves dos dois aparelhos). A DHT e os servidores STUN só veem uns poucos bytes de endereços.
Quando os **dois** lados estão atrás de NAT simétrico, o *hole punching* IPv4 pode falhar.
Uma rede que bloqueia todo o tráfego UDP impede a conexão direta. A barra de status mostra a
publicação na DHT e, nos detalhes, o tipo de NAT e o mapeamento de porta.

**Starlink:** funciona por IPv6 direto ou por *hole punching* (o CGNAT dela costuma ser "NAT fácil").
Quedas de poucos segundos na troca de satélite não mudam o que o app publica nem derrubam a sessão,
que aguenta até 45 s sem resposta. Se o endereço público do **host** mudar no meio da sessão, é preciso
conectar de novo.

**Contra falsificação:** o controlador só aceita a chave que corresponde ao ID digitado e lembra a
chave de cada host já acessado (`known_hosts.json`); uma chave diferente para o mesmo ID é recusada.
Quem controla pode ainda comparar o código mostrado nas duas telas, por exemplo por telefone.

**O que o aceite permite:** quem recebe dá a quem pediu, e à IA, acesso a arquivos, comandos, tela,
mouse e teclado, com as permissões do próprio usuário. O nome no pedido é informado por quem pede (o
app só o limpa e encurta) e não prova identidade, então aceite só pedidos que você está esperando.
Durante a sessão, o aviso de acesso ativo, o registro de atividade e os botões **Retirar controle da
tela** e **Encerrar acesso** ficam à disposição de quem recebe, sem exigir nada.

## Atualização automática

O app consulta as releases deste repositório ao abrir e a cada 6 horas.
Quando há versão nova, aparece **Atualizar para vX** na barra de status. O app baixa o executável
da plataforma, confere o SHA-256 publicado na release e o troca pelo atual. A nova versão entra ao
clicar em **Reiniciar**. Builds de desenvolvimento não se atualizam, e `RCD_NO_UPDATE=1` desliga a
verificação.

No macOS, o app troca o conteúdo do `.app` pela versão assinada com o certificado do projeto.
O macOS reconhece essa assinatura e mantém as permissões de Acessibilidade e Gravação de Tela
após cada atualização. Apps atualizados até a v0.1.7 trocavam só o executável e eram assinados de
novo, em modo ad hoc, nesta máquina. Nesses, aparece **Reinstalar vX** uma vez; depois disso,
clique em **Permitir** no cartão de permissões, ative de novo e reabra o app.

A chave privada do certificado fica no secret `MACOS_SIGNING_KEY` do repositório. Sem ela, o CI
recusa publicar uma release para macOS.

## Configuração

Tudo se ajusta pela interface. As variáveis de ambiente abaixo servem para casos especiais e
prevalecem sobre a interface.

| Variável | Padrão | Uso |
|---|---|---|
| `RCD_BACKEND` | o escolhido no app | `cli`, `anthropic`, `codex` ou `openai`. Com outro valor, nada é enviado e o app mostra o motivo |
| `RCD_CLAUDE_PATH` | procurado no `PATH` | Caminho do executável `claude` |
| `RCD_CODEX_PATH` | procurado no `PATH` | Caminho do executável `codex` |
| `ANTHROPIC_API_KEY` | nenhum | Chave da API da Anthropic, quando nenhuma foi salva no app |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | Endereço da API da Anthropic. O da OpenAI é fixo |
| `OPENAI_API_KEY` | nenhum | Chave da API da OpenAI, quando nenhuma foi salva no app |
| `RCD_MODEL` | `claude-opus-5-5`; na API da OpenAI, `gpt-6.2-sol`; no Codex, o que ele recomenda | ID do modelo inicial, que precisa ser do serviço em uso. A lista no app vem do próprio serviço |
| `RCD_EFFORT` | `medium`; na OpenAI e no Codex, o padrão do modelo | Esforço inicial: `low`, `medium`, `high`, `xhigh` ou `max`. Alguns modelos da OpenAI aceitam `none` |
| `RCD_PORT` | `47800` | Porta UDP do app (se estiver ocupada, usa qualquer uma livre) |
| `RCD_ROOT` | pasta do usuário | Diretório de trabalho do host |
| `RCD_CONFIG_DIR` | pasta de configuração do sistema | Onde ficam o ID (`identity.json`), o serviço de IA escolhido e a chave da Anthropic (`claude.json`), as conversas salvas (`sessions/`) e as pastas dos CLIs (`claude-code/` e `codex/`, esta com o login do Codex) |
| `RCD_NO_UPDATE` | — | Desliga a atualização automática |

## Desenvolvimento

```sh
cargo test -p rcd-core                          # protocolo, rede, ferramentas, host/controlador, agente
cargo run -p rcd-core --example claude_smoke    # ponta a ponta com o Claude real (CLI, ou API com RCD_BACKEND=anthropic)
cargo run -p rcd-app                            # o app
```

| Crate | Conteúdo |
|---|---|
| `crates/rcd-core` | Tudo o que não é janela, testado sem GPUI. Inclui protocolo, ID e rede (`net`: STUN, DHT, hole punching, mapeamento de porta, QUIC). Também descoberta na rede local, host (aceite, ferramentas, PTY) e controlador. E ainda o agente (`agent`: API da Anthropic; `agent/cli`: Claude Code CLI; `agent/codex`: Codex CLI; `agent/openai`: API da OpenAI), a conversa e a troca de serviço (`chat`), o histórico (`history`), permissões e atualizador. |
| `crates/rcd-app` | A interface em GPUI: thread, editor, árvore, terminal, transferências e diálogo de aceite. |

Os testes de ponta a ponta (`crates/rcd-core/tests/e2e.rs`) sobem host e controlador reais na
mesma máquina. Eles também exercitam o agente contra uma Messages API falsa e contra um `claude`
falso que fala o `stream-json` do CLI. Os do Codex (`codex_*.rs`) usam um `codex` falso, sem rede e sem
conta.

No macOS, o build usa a feature `runtime_shaders` do GPUI e precisa só das Command Line Tools. No
Windows, precisa do Windows SDK (o `fxc.exe`). Se o GPUI não o encontrar, defina `GPUI_FXC_PATH`.

## Releases

São automáticas. Cada push na `main` que passa nas verificações vira uma release: o workflow
`CI/CD` calcula a próxima versão a partir da última tag, compila macOS (Apple Silicon e Intel) e
Windows com essa versão embutida, cria a tag e publica a release com os `.zip` e os executáveis
que o atualizador usa. Pull requests só passam pelas verificações.

- **Patch por padrão:** `v0.1.0` → `v0.1.1` → `v0.1.2`.
- **Minor ou major:** em Actions → CI/CD → *Run workflow*, escolha `minor` ou `major`. Outra
  opção é subir `version` em `Cargo.toml`, que funciona como piso: com `1.0.0` lá, a próxima
  release é `v1.0.0`.
- **Sem release:** inclua `[skip release]` na primeira linha da mensagem do commit. Mudanças só em `.md` também não
  geram release.

Para ver qual seria a próxima versão: `scripts/next-version.sh` (com as tags atualizadas, `git
fetch --tags`).

## Licença

MIT. Veja o campo `license` em [`Cargo.toml`](Cargo.toml).
