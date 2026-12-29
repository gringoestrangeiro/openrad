# OpenRad — guia do CLI

Este guia descreve o CLI do código atual do OpenRad, incluindo o comando
`broadcast-peer`. CLI e desktop usam o mesmo serviço, perfil, identidade e
preferências de conexão. O [guia em inglês](cli.md) contém a documentação
equivalente do projeto.

Os nomes, RIDs e endereços usados nos exemplos são ilustrativos.

## Executar o CLI

Nos exemplos, `openrad` representa o executável disponível no `PATH`. No Linux,
a partir da raiz do projeto, o binário compilado está em
`./target/release/openrad`. Em um arquivo de distribuição extraído, execute
`./openrad`. No PowerShell, use `.\openrad.exe` no diretório do programa.

Para compilar o workspace a partir do código-fonte, com Rust 1.95 ou superior:

```sh
cargo build --workspace --release --locked
```

No Linux, execute o cliente como usuário normal. Somente o auxiliar temporário
que configura a interface TAP recebe privilégios; permita a autorização do
Polkit ao conectar. Ambientes sem agente de autorização precisam configurar
essa permissão conforme o [guia do Linux](linux.md#tap-permissions).

No Windows, o suporte é experimental. É necessário instalar o adaptador
TAP-Windows6 dedicado do OpenRad e executar com elevação. O instalador pode
preparar o CLI sem abrir o desktop:

```powershell
.\OpenRad-Setup.exe --no-launch
```

Consulte o [guia do Windows](windows.md) para instalação, recuperação e limites
da validação da plataforma. Ao trocar de compilação, mantenha os executáveis
CLI e desktop juntos. Um serviço já iniciado continua executando o código
antigo até ser encerrado e iniciado novamente.

## Sintaxe, opções e ajuda

```text
openrad [OPÇÕES] COMANDO [ARGUMENTOS] [OPÇÕES_DO_COMANDO]
```

| Opção | Efeito |
| --- | --- |
| `--data-dir CAMINHO` | Seleciona o perfil. Use o mesmo caminho em todos os comandos e no desktop. |
| `--language system\|en\|pt\|ru\|vi` | Define o idioma desta execução. O padrão é `system`. |
| `--json` | Imprime a resposta em JSON para uso em scripts. |
| `-h`, `--help` | Mostra a ajuda geral ou a ajuda de um comando. |
| `-V`, `--version` | Mostra a versão do executável. |

```sh
openrad --help
openrad --version
openrad join --help
openrad broadcast-peer --help
openrad --language pt status
```

O idioma automático segue as variáveis de locale do sistema. Idiomas não
suportados usam inglês. Comandos, opções, nomes informados pelo usuário e
valores do JSON continuam com seus valores originais.

## Primeiro uso e identidade

Registre uma identidade uma única vez para o perfil:

```sh
openrad init --node-name meu-dispositivo
openrad start
openrad status
```

Se você já tem um arquivo de identidade do OpenRad, importe-o:

```sh
openrad init --identity identidade.json
```

A importação reutiliza a identidade e não registra outro dispositivo. O comando
`init` recusa sobrescrever uma identidade existente ou inicializar um perfil
em uso. Se a identidade já está no armazenamento de credenciais do desktop,
os dois frontends a reutilizam; um armazenamento bloqueado deve ser
desbloqueado antes de tentar registrar outra identidade.

O CLI salva identidades provisionadas/importadas no arquivo privado
`profile/identity.json`, dentro do perfil. No Linux, o diretório usa permissão
`0700` e o arquivo usa `0600`. Arquivos de identidade aceitos pelo CLI são
limitados a 64 KiB. Preserve uma cópia de segurança e trate esse arquivo como
uma credencial.

Para ambientes controlados, `init` também aceita `--host ENDEREÇO` e
`--modulus ARQUIVO`, que substituem o servidor de registro e o módulo RSA. O
módulo é salvo no perfil para as próximas conexões.

## Perfis e serviço compartilhado

O perfil padrão no Linux é `$XDG_STATE_HOME/openrad`, normalmente
`~/.local/state/openrad`. No Windows, é `%LOCALAPPDATA%\openrad`. Quando
apropriado, um perfil existente do desktop é preservado para reutilizar a
identidade já salva.

Para usar outro perfil:

```sh
openrad --data-dir /caminho/do/perfil start
openrad --data-dir /caminho/do/perfil status
openrad --data-dir /caminho/do/perfil peers
openrad --data-dir /caminho/do/perfil broadcast-peer 123456
```

Informe esse mesmo `--data-dir` ao desktop. Perfis diferentes podem ter
identidades e configurações diferentes.

| Comando | Comportamento |
| --- | --- |
| `start` | Inicia o serviço em segundo plano ou reutiliza o serviço desse perfil. |
| `start --no-tap` | Inicia o serviço e os canais com peers sem criar a interface de rede para tráfego das aplicações. |
| `status` | Mostra o estado do serviço, da interface, das redes, dos peers e do tráfego. |
| `stop` | Encerra a sessão compartilhada e limpa a configuração de interface criada para a sessão. |

`start` retorna quando o serviço local aceita comandos; a autenticação ainda
pode estar em andamento. Consulte `status` para acompanhar `connecting`,
`connected`, `reconnecting` ou um erro. Rodar `start` novamente reutiliza o
serviço, inclusive quando o desktop já está aberto.

Fechar o terminal ou a janela do desktop mantém o serviço conectado. O comando
`stop` e o botão **Desconectar** do desktop encerram a sessão dos dois
frontends. No Linux, a interface TAP temporária é removida ao encerrar. No
Windows, a configuração da sessão é removida e o adaptador instalado permanece.

Após substituir os binários, carregue a nova compilação encerrando e iniciando
o serviço quando puder interromper a sessão:

```sh
openrad stop
openrad start
```

## Redes, peers e conexão

```sh
openrad networks
openrad peers
openrad search minecraft
openrad join 'Rede Pública de Exemplo'
openrad ping 123456
```

`networks` lista nome, ID e seu papel nas redes. `peers` mostra RID, nome,
endereço da VPN, estado de conexão e transporte escolhido. Use o RID para
comandos que exigem um membro específico.

`search` aceita uma consulta opcional e `--cursor NÚMERO` para continuar a
paginação. Redes privadas são acessadas pelo nome exato e pela senha. Um
membro pendente de aprovação não pode trocar tráfego até ser aprovado pelo
administrador. Os peers precisam estar online e autorizados para trocar
pacotes; o serviço acompanha novas presenças automaticamente.

Para testar uma conexão já autenticada:

```sh
openrad ping 123456
```

O RTT é medido pelo canal do peer, com prazo de 3.000 ms. Isso exige uma
conexão estabelecida com o peer; um estado apenas online não basta.

Para mudar o nome do seu dispositivo ou a política de transporte:

```sh
openrad rename novo-nome
openrad force-relay true
openrad force-relay false
```

`rename` mantém identidade, credenciais, endereço e associações às redes. Uma
sessão ativa reconecta para anunciar o nome novo. `force-relay true` salva o
uso exclusivo de relays e reconecta sem tentativas diretas TCP/UDP.
`force-relay false` restaura a seleção normal de transporte. Essas preferências
também são usadas pelo desktop.

## Incluir ou excluir peers do broadcast de saída

A seleção permite enviar broadcasts somente para um ou vários peers, ou enviar
para todos os peers elegíveis **exceto** os escolhidos. Cada comando substitui a
seleção inteira. CLI e desktop compartilham a mesma preferência salva pelo RID;
a configuração antiga de um único peer é mantida como lista de inclusão.

```sh
openrad broadcast-peer                           # Consultar a seleção.
openrad broadcast-peer 123456 789012              # Enviar somente a estes peers.
openrad broadcast-peer --exclude 123456           # Excluir um peer do envio.
openrad broadcast-peer --exclude 123456 789012    # Excluir vários peers.
openrad broadcast-peer 26.1.2.3 'Nome do peer'     # Selecionar por IP/nome exato.
openrad broadcast-peer --all                      # Voltar a enviar a todos.
openrad broadcast-peer 0.0.0.0                    # A mesma restauração.
```

RIDs funcionam com o serviço parado e não iniciam uma conexão. Nomes e IPs
precisam da lista de peers carregada e devem identificar um único dispositivo.
Nomes numéricos são interpretados como RIDs. Duplicatas são removidas; se qualquer
destino for inválido ou ambíguo, a alteração inteira é rejeitada e a seleção
anterior permanece salva. São permitidos até 1024 destinos, de 1 a 256 bytes cada.
O RID `0` é inválido. Use `0.0.0.0` sozinho e sem `--exclude`; `--all` não pode
ser combinado com destinos nem com `--exclude`.

A configuração é aplicada sem reconectar, na próxima atualização do laço de
controle do serviço. Quadros que já estavam na fila mantêm a seleção anterior.
Peers offline, não autenticados ou não autorizados não recebem tráfego. A inclusão
não envia a peers fora da lista como alternativa. A exclusão continua valendo
quando o peer reconecta. Sem destinos utilizáveis, o quadro é descartado; as
filas continuam limitadas e sem bloquear a interface.

A regra cobre o MAC Ethernet de broadcast `ff:ff:ff:ff:ff:ff`, broadcasts IPv4
válidos e anúncios ARP gratuitos. Unicast, multicast e broadcasts recebidos
mantêm o comportamento atual. IPs, MACs e conteúdo dos quadros permanecem iguais.
A inclusão também direciona pedidos ARP com MAC de broadcast somente aos peers
selecionados. A exclusão preserva o destino normal do pedido ARP e remove os
RIDs excluídos. Essas restrições podem impedir a resolução ARP de outros peers.

Cada destinatário recebe pelo seu canal TCP direto, UDP direto ou relay. O cliente
não pede ao servidor que distribua um pacote para toda a rede. Broadcasts recebidos
vão para a interface local, sem retransmissão aos outros peers. A lista pode incluir
peers de todas as redes autorizadas compartilhadas pelo perfil.

No desktop, abra **Configurações → Broadcasts de saída**, marque vários peers e
escolha **Enviar somente aos peers selecionados** ou **Excluir os peers selecionados**.
Também é possível informar RIDs, nomes exatos ou IPs, um por linha. Use
**Aplicar seleção de broadcast** para salvar ou **Enviar a todos os pares** para
restaurar a distribuição normal. Salvar outras preferências não sobrescreve a
seleção de broadcast.

## Bloqueio furtivo

```sh
openrad block 26.1.2.3              # Ignorar o endereço e não enviar nada a ele.
openrad block 26.1.2.3 --incoming   # Só ignorar os pacotes que vêm dele.
openrad block 26.1.2.3 --outgoing   # Só parar de enviar a ele.
openrad blocked                     # Listar endereços e direções.
openrad unblock 26.1.2.3
```

Um IP da VPN com bloqueio furtivo age como se não existisse: os pacotes dele são
ignorados (`--incoming`), nada é enviado a ele, incluindo ARP e broadcasts
(`--outgoing`), ou as duas coisas (padrão). O canal com o peer continua
autenticado e conectado: os keepalives seguem, `openrad ping` ainda mede o RTT, e
desbloquear restaura o tráfego na hora, sem reconectar. Repetir `block` muda a
direção. A lista fica salva no perfil, vale para quem estiver com o endereço,
é aplicada ao vivo com o serviço rodando e funciona com o serviço parado. O
desktop compartilha a lista em **Configurações → Bloqueio furtivo**. Limite de
1024 endereços; endereços não especificados, de broadcast, multicast e loopback
são recusados. O tráfego bloqueado não é contado como descartado. O bloqueio de
saída não tem custo por pacote; o de entrada custa uma verificação por registro
recebido, sem analisar nem enfileirar os quadros bloqueados.

## Redes privadas e senhas

As senhas são lidas de arquivos UTF-8, nunca de um argumento contendo a senha.
O arquivo é limitado a 4 KiB; a senha deve ter entre 6 e 256 caracteres. Uma
quebra de linha final LF ou CRLF é removida.

Exemplo no Bash, com entrada oculta e arquivo privado:

```sh
umask 077
read -r -s -p 'Senha da rede: ' senha_rede
printf '\n'
printf '%s\n' "$senha_rede" > senha-rede.txt
unset senha_rede

openrad create 'Amigos LAN' --password-file senha-rede.txt
```

No outro dispositivo:

```sh
openrad join 'Amigos LAN' --password-file senha-rede.txt
```

Transfira a senha por um meio apropriado e remova as cópias temporárias quando
não forem mais necessárias. O serviço não salva as senhas de rede no perfil.

## Administração e recuperação

Os comandos de administração exigem o papel correspondente na rede:

```sh
openrad grant-admin 'Amigos LAN' 123456
openrad revoke-admin 'Amigos LAN' 123456
openrad kick 'Amigos LAN' 123456
openrad leave 'Amigos LAN'
openrad delete 'Amigos LAN' --yes
```

Para selecionar a rede nesses comandos, use nome exato ou ID de `networks`.
Se o nome for ambíguo, use o ID. `kick` remove a associação; não constitui um
banimento permanente. `delete` remove a rede para todos e exige `--yes`.
Deixar a rede pode ser recusado quando você é o último administrador; nesse
caso, conceda administração a outro membro ou exclua a rede.

Para recuperar conexões ou repetir a configuração da interface:

```sh
openrad retry-peers
openrad retry-interface
```

`retry-peers` solicita novas tentativas com a política de recuperação do
serviço. `retry-interface` repete a configuração da TAP após você resolver
o problema de driver ou autorização. Uma operação de rede que expirou pode
ter chegado ao servidor; confira `status` e `networks` após a reconexão antes
de repetir uma alteração cujo resultado ficou incerto.

## Chat

Os chats de rede do Radmin VPN (um por rede pública ou privada em que você
entrou) e os chats privados 1:1 passam pela sessão autenticada com o servidor
de coordenação, não pelos canais entre peers. Por isso funcionam sem interface
TAP (`start --no-tap`) e com peers desconectados da VPN. `DESTINO` é exatamente
um entre `--network NOME|ID` (uma rede em que você entrou), `--rid RID` (chat
privado com esse peer) ou `--chat ID` (de `chat list`).

```sh
openrad chat list
openrad chat send --network 'Friends LAN' olá a todos
openrad chat history --network 'Friends LAN' --count 20
openrad chat send --rid 123456789 oi
openrad chat edit --rid 123456789 ID_MENSAGEM 'oi de novo'
openrad chat delete --rid 123456789 ID_MENSAGEM
openrad chat listen
```

As linhas do histórico terminam com `#ID_MENSAGEM` para `edit`, `delete` e
`read`. Chats de rede não exigem entrada separada; chats privados são abertos
pelo primeiro `send` (ou `open`) e reabertos pela próxima mensagem depois de
`close`. O servidor recusa uma segunda mensagem em cerca de dois segundos;
por isso o serviço espaça envios e edições em 2 s e repete automaticamente a
recusa por flood. Excluir a mensagem de outro membro é recusado (`server error
20`). Mensagens privadas recebidas são marcadas como entregues
automaticamente; `read` (e o desktop, com o chat aberto) envia a confirmação de
leitura. O texto das mensagens aparece em `history`/`listen` e no desktop, mas
nunca nos diagnósticos. `listen` consulta o registro limitado de eventos do
serviço (256 eventos); um ouvinte interrompido informa eventos pulados em vez
de repeti-los. O formato do protocolo está em
[`clients/python/docs/CHAT.md`](../clients/python/docs/CHAT.md).

## Servidor personalizado

Um servidor próprio que fale o protocolo do OpenRad pode substituir o
oficial. Informe o IPv4, a porta de controle e o arquivo do módulo RSA público
(por exemplo, o `modulus.bin` que o [`openrad-server`](../server/README.md) deste repositório grava ao lado do banco):

```sh
openrad stop
openrad server set --host 192.0.2.10 --port 18301 --modulus modulus.bin
openrad init --node-name meu-dispositivo   # só na primeira vez neste servidor
openrad start
openrad server reset                       # volta ao servidor oficial
```

A porta (padrão 17301) vale para cadastro, sessão anexada e coordenador de
peers. O módulo precisa ter 87–1024 bytes e é validado antes de salvar. Pare o
serviço antes de trocar de servidor. Cada servidor guarda a própria identidade
no perfil (`servers/IPV4-PORTA/` para servidores personalizados); trocar só
muda a seleção em `server.json`, nunca apaga nem recadastra uma identidade, e
voltar restaura a anterior. `--modulus` pode ser omitido ao voltar a um
servidor já usado neste perfil.

## Referência rápida de comandos

Os argumentos em maiúsculas são marcadores para os valores que você fornece.

| Comando | Finalidade |
| --- | --- |
| `init --node-name NOME` | Registrar e salvar uma identidade nova. |
| `init --identity ARQUIVO` | Importar uma identidade existente. |
| `start [--no-tap]` | Iniciar ou reutilizar o serviço. |
| `status` | Consultar o estado da sessão e da interface. |
| `stop` | Encerrar a sessão compartilhada. |
| `networks` | Listar redes, IDs e papéis. |
| `peers` | Listar peers, RIDs, IPs, estados e transportes. |
| `search [CONSULTA] [--cursor NÚMERO]` | Buscar redes públicas e continuar a paginação. |
| `join REDE [--password-file ARQUIVO]` | Entrar em uma rede pública ou privada. |
| `create REDE --password-file ARQUIVO` | Criar uma rede privada. |
| `leave REDE` | Sair de uma rede. |
| `delete REDE --yes` | Excluir uma rede administrada. |
| `kick REDE RID` | Remover um membro. |
| `grant-admin REDE RID` | Conceder administração. |
| `revoke-admin REDE RID` | Revogar administração. |
| `retry-peers` | Solicitar recuperação dos canais de peers. |
| `retry-interface` | Repetir a configuração da interface. |
| `ping RID` | Medir RTT pelo canal autenticado de um peer. |
| `rename NOME` | Mudar o nome do dispositivo preservando a identidade. |
| `broadcast-peer [DESTINO ...] [--exclude] [--all]` | Consultar, incluir ou excluir peers do broadcast de saída. |
| `block IP_VPN [--incoming\|--outgoing]` | Bloqueio furtivo: descartar o tráfego do endereço mantendo o peer conectado. |
| `unblock IP_VPN` | Remover um bloqueio furtivo. |
| `blocked` | Listar endereços com bloqueio furtivo. |
| `force-relay true\|false` | Ativar ou desativar o uso exclusivo de relay. |
| `server [show]` | Mostrar o servidor usado pelo perfil e se há identidade salva nele. |
| `server set --host IPV4 [--port PORTA] [--modulus ARQUIVO]` | Usar um servidor próprio compatível com o protocolo. |
| `server reset` | Voltar ao servidor oficial e à identidade salva dele. |
| `chat list` | Listar chats de rede e chats privados. |
| `chat send DESTINO TEXTO...` | Enviar uma mensagem; `--rid` abre um chat privado se necessário. |
| `chat history DESTINO [--count N] [--before ID\|--after ID]` | Buscar mensagens no servidor. |
| `chat open RID` | Abrir ou reabrir um chat privado com um peer. |
| `chat read DESTINO [--message ID]` | Enviar confirmação de leitura (padrão: a mensagem mais recente). |
| `chat typing DESTINO` | Enviar aviso de digitação. |
| `chat edit DESTINO ID_MENSAGEM TEXTO...` | Editar uma de suas mensagens. |
| `chat delete DESTINO ID_MENSAGEM...` | Excluir suas mensagens. |
| `chat close DESTINO` | Fechar um chat privado. |
| `chat listen [--duration SEGUNDOS]` | Mostrar eventos de chat recebidos (linhas JSON com `--json`). |

Aliases disponíveis: `provision` para `init`, `public-networks` para `search`,
`create-network` para `create` e `delete-network` para `delete`.

## JSON e códigos de saída

Para scripts, use `--json` e verifique também o código de saída do processo:

```sh
openrad --json status
openrad --json peers
openrad --json broadcast-peer
```

A resposta tem os campos `ok`, `message` e `data`. Exemplo ilustrativo de
consulta de um destino salvo:

```json
{"ok":true,"message":"Outgoing broadcasts: RID 123456","data":{"broadcast_peer":123456,"broadcast_peers":{"mode":"include","peers":[123456]}}}
```

`data.broadcast_peers` informa `{"mode":"all"}` ou `{"mode":"include","peers":[...]}` / `{"mode":"exclude","peers":[...]}`. O campo de compatibilidade `data.broadcast_peer` contém um RID somente na inclusão de um único peer; nos demais casos, é `null`.
As chaves e mensagens do JSON permanecem estáveis independentemente do idioma
selecionado. Uma execução bem-sucedida retorna `0`; uma falha retorna um código
não zero. Erros anteriores à obtenção de uma resposta podem aparecer somente
em stderr, sem produzir JSON em stdout.

## Diagnóstico

O perfil contém os diagnósticos de conexão em `diagnostics/`. No Linux, o log
do serviço também fica no perfil, em `service.log`. No Windows, o serviço em
segundo plano registra a inicialização em `cli-daemon-startup.log`, no diretório
de logs do OpenRad, sem herdar os handles de saída da CLI. No Linux, o diretório
de logs costuma ser `~/.local/share/OpenRad/logs`; `OPENRAD_LOG_DIR` permite
alterá-lo. Esses registros podem conter identificadores, endereços e nomes de
redes, mas não devem conter senhas, chaves de sessão ou conteúdo de pacotes.

| Situação | Ação |
| --- | --- |
| Serviço parado | Execute `start` e acompanhe `status`. |
| Interface indisponível | Resolva a autorização no Linux ou o driver/elevação no Windows e execute `retry-interface`. |
| Nome/IP do destino de broadcast não pode ser selecionado | Aguarde a lista de peers carregar, consulte `peers` ou informe um RID. |
| Nome/IP do destino é ambíguo | Informe o RID do dispositivo correto. |
| Broadcasts não chegam aos outros peers | Consulte `broadcast-peer`; use `broadcast-peer --all` para restaurar a distribuição. |
| Peer selecionado não recebe | Confira conexão, associação autorizada e política de tráfego; os frames não ficam guardados para depois. |
| Resolução ARP de outros peers falha no modo restrito | Restaure todos os destinatários ou considere o direcionamento dos pedidos ARP ao peer escolhido. |
| Serviço rejeita um comando do CLI novo | Encerre o serviço antigo e inicie os binários da mesma compilação nova. |
