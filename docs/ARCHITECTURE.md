# Architecture

## Vue d’ensemble
Cobra est un workspace Cargo qui archive des emails IMAP, en extrait les documents, les fait classer par une IA puis les dépose dans Dropbox.

Le pipeline comporte quatre programmes indépendants. Chacun lit le même `config.yml` et reprend le travail du précédent sur disque :

```
IMAP ──► imap-rusty-reader ──► .eml
                                 │
                                 ▼
                             parse-ia ──► bundles JSON + XML + pièces jointes
                                                │
                                                ▼
                                           ai-enrich ──► <bundle>.ai.json
                                                              │
                                                              ▼
                                                        dropbox-filer ──► Dropbox /<racine>/A_TRAITER/
                                                                          + dropbox_uploads.parquet
```

Aucun programme n’appelle les autres. Le disque sert d’interface. Chaque étape est idempotente et peut être relancée seule.

`run_cobra_pipeline.py` lance les quatre binaires de `target/release` dans l’ordre. Il s’arrête au premier code de sortie non nul.

## Crates du workspace
| Crate | Type | Rôle |
|---|---|---|
| `cobra-config` | bibliothèque | Résout les références de secrets `"=${VAR}"` / `"${VAR}"` |
| `imap-rusty-reader` | binaire | Lit les comptes IMAP et écrit des `.eml` |
| `parse-ia` | binaire | Lit les `.eml` et écrit un bundle de métadonnées par pièce jointe |
| `ai-enrich` | binaire | Résume et classe chaque bundle via l’API Messages de Claude |
| `dropbox-filer` | binaire | Uploade les documents et leur XML enrichi dans Dropbox, puis les archive dans une table Parquet |

`cobra-config` n’est pas un binaire par défaut (`default-members`).

## Configuration et secrets
Chaque binaire a son propre `config.rs`. Il désérialise avec `serde_yaml` uniquement les champs dont il a besoin dans le `config.yml` commun.

Les champs sensibles passent par `cobra_config::resolve_secret` :
- mots de passe IMAP ;
- `aiApiKey` ;
- identifiants Dropbox.

Une valeur entière `"=${NOM}"` ou `"${NOM}"` est remplacée par la variable d’environnement `NOM`. Une variable absente ou vide provoque une erreur. Toute autre valeur est utilisée telle quelle. `parse-ia` ne manipule aucun secret et ne dépend donc pas de `cobra-config`.

Côté Dropbox, les variables standard (`DROPBOX_ACCESS_TOKEN`, `DROPBOX_APP_KEY`…) sont prioritaires sur les champs YAML.

## Arborescence sur disque
```
<emailFolder>/
├── message-id.v2.json                 # index imap-rusty-reader
├── dropbox_uploads.parquet            # archive dropbox-filer
└── <account.name>/
    ├── <contact ou dossier IMAP>/
    │   └── <email>.eml
    └── <parseIaFolder>/                # parse-ai par défaut
        └── <contact ou dossier IMAP>/
            └── <email>/                # un dossier par .eml
                ├── contrat.pdf         # pièce jointe extraite
                ├── contrat.json        # métadonnées parse-ia
                ├── contrat.xml         # structure MIME + corps + métadonnées
                ├── contrat.ai.json     # résultat ai-enrich
                ├── contrat.ai.meta.json
                ├── contrat.ai.error.json       # seulement en cas d’échec
                └── contrat.dropbox.error.json  # seulement en cas d’échec
```

Un **bundle** est l’ensemble des fichiers qui partagent le même nom de base, ici `contrat`. Les étapes suivantes associent les fichiers par ce nom de base, pas par le nom de l’email.

## imap-rusty-reader
C’est une réécriture Rust du projet Java `imap-reader`, avec le même format YAML et les mêmes logs.

### Déroulement
1. Charger la configuration.
2. Lire `message-id.v2.json`.
3. Compléter l’index avec les `Message-ID` des `.eml` déjà sur disque.
4. Pour chaque compte, ouvrir une session IMAP (TLS ou non selon `sslEnabled`).
5. Lire les dossiers `imapInFolder` et `imapOutFolder`.
6. Écrire chaque message inconnu en `.eml`.
7. Réécrire l’index.

### Traitement d’un message
1. Récupérer le message et extraire son `Message-ID`.
2. Si l’index le connaît déjà, l’ignorer.
3. Sinon, lire `From` (dossier entrant) ou `To` (dossier sortant).
4. Calculer le dossier cible :
   - par contact `Nom (email)` si `group: true` ;
   - par dossier IMAP sinon.
5. Écrire le `.eml`. Le sujet est préfixé par `🔴` pour un message entrant et par `🔵` pour un message sortant.
6. Aligner la date du fichier sur celle du message.
7. Ajouter le `Message-ID` à l’index.

### Modules
- `main.rs` : orchestration.
- `config.rs` : configuration et résolution des mots de passe.
- `mail_reader.rs` : session IMAP, lecture des dossiers et des messages, calcul du dossier cible, écriture des `.eml`, reconstruction de l’index.
- `index_store.rs` : lecture et écriture de `message-id.v2.json`.
- `utils.rs` : nettoyage des noms de fichiers, extraction de `Nom <email>`, décodage MIME, réparation du mojibake.
- `logging.rs` : `env_logger` réglé pour n’afficher que le message brut.

### Différences volontaires avec le Java
- `tokio` + `async-imap` à la place de JavaMail.
- Index JSON lisible à la place de `message-id.idx`, qui était une sérialisation Java.
- Lecture des en-têtes `.eml` avec `mailparse`.

### Points de vigilance
- `group: true` change la forme des sous-dossiers.
- `recover: true` retraite les messages présents sur le serveur mais disparus du disque.
- Le comportement des serveurs IMAP réels reste à valider par des tests d’intégration.

## parse-ia
Programme synchrone, sans réseau.

### Déroulement
1. Parcourir récursivement `<emailFolder>/<compte>/`.
2. Pour chaque `.eml`, calculer le dossier de sortie `<parseIaFolder>/<chemin relatif>/<email>/`.
3. Si ce dossier existe déjà, ignorer l’email : c’est le mécanisme d’idempotence.
4. Extraire les pièces jointes. Les images intégrées et les fichiers temporaires sont ignorés.
5. Pour chaque pièce jointe, écrire un bundle :
   - `<stem>.json` : contexte de l’email (`message_id`, sujet, date ISO, auteur, destinataires, cc, bcc) et une seule entrée `attachments[0]` (nom d’origine, type MIME, taille, `md5`, texte PDF éventuel) ;
   - `<stem>.xml` : structure MIME utile, corps en `CDATA` (`text/plain` de préférence, sinon HTML converti en Markdown) et JSON de métadonnées dans `doka-custom`.
6. Si aucun bundle n’a pu être écrit, supprimer le dossier de l’email et signaler l’erreur.

### Email sans pièce jointe
`parse-ia` crée un bundle virtuel `email-body.json` / `email-body.xml` :
- `attachments[0]` s’appelle `email-body.xml` et porte `is_email_body: true` ;
- son `md5` et sa taille sont ceux du `.eml` source, ce qui distingue deux emails au corps identique ;
- aucun fichier de pièce jointe n’est écrit. La suite du pipeline traite ce bundle comme les autres.

### Texte des PDF (`pdf_text.rs`)
1. Extraction native avec `pdf-extract`. Un panic de la bibliothèque est capturé et converti en erreur.
2. Si le texte est vide, OCR avec `pdftoppm` + `tesseract`, quand ces outils sont installés.
3. Le texte et la méthode utilisée sont enregistrés dans le JSON.

### Modules
- `main.rs` : un `BackupParser` par compte.
- `parser.rs` : parcours des dossiers, extraction des pièces jointes, écriture du JSON et du XML, conversion HTML → Markdown.
- `pdf_text.rs` : extraction native et OCR.
- `utils.rs` : nettoyage des noms, réparation du mojibake, chemins uniques.

## ai-enrich
Programme asynchrone (`tokio`, `reqwest`). Il appelle l’API Messages de Claude en HTTP direct, car il n’existe pas de SDK officiel en Rust. Modèle par défaut : `claude-haiku-5-5`. Il ne fait rien si `aiEnabled: false`, et s’arrête si `aiModel` n’est pas un modèle Claude.

### Déroulement
1. Lire `AGENTS.md` (`agents.rs`) :
   - la taxonomie `main_folder` → `sub_folder` ;
   - le schéma JSON de sortie.

   Le schéma est durci : objets fermés, champs non requis rendus nullables, énumérations de dossiers injectées dans `attachment_summaries[]` et contraintes sur les couples dossier / sous-dossier. Les anciens schémas qui plaçaient la classification à la racine sont migrés.

   Deux versions du schéma coexistent. Le schéma complet, avec une branche `anyOf` par dossier principal, sert à la validation locale. Le schéma envoyé à l’API retire ces branches, car Claude refuse un `anyOf` placé à côté de `type` ou `properties` et limite les champs de type union à 16.
2. Repérer les bundles qui ont `<stem>.json` et `<stem>.xml`.
3. Calculer un hash SHA-256 des entrées (bundle + `AGENTS.md`). Ignorer le bundle si `<stem>.ai.meta.json` contient déjà ce hash, sauf avec `--force`.
4. Construire l’entrée envoyée au modèle :
   - JSON et contenu XML compactés ;
   - fichiers texte et texte PDF injectés en texte ;
   - images JPEG, PNG, GIF ou WebP envoyées en base64 dans la requête, seulement si `aiSendRawImages: true` ;
   - pour `is_email_body`, le corps du message sert de document.
5. Appeler l’API Messages avec la sortie structurée (`output_config.format`, type `json_schema`). Les instructions forment un prompt système marqué `cache_control`, relu depuis le cache aux appels suivants. `aiMaxTokens` et `aiEffort` sont transmis s’ils sont définis.
6. Remettre dans la bonne casse les valeurs d’énumération (importance, dossiers), que Claude ne garantit pas. Valider la réponse avec `jsonschema` et contrôler la taxonomie. Si elle est invalide, envoyer une requête de réparation contenant la sortie fautive et l’erreur, jusqu’à `aiRetryCount` fois.
7. Écrire `<stem>.ai.json` et `<stem>.ai.meta.json` (hash, modèle, `response_id`, usage), puis supprimer un éventuel `.ai.error.json`.

En cas d’échec, l’erreur est écrite dans `<stem>.ai.error.json` et le bundle suivant est traité. Avec `--dry-run`, la requête est écrite dans `<stem>.ai.request.json` sans appel réseau.

### Client Claude (`client.rs`)
- En-têtes `x-api-key` et `anthropic-version: 2026-10-21`.
- Délai minimal entre deux appels (`aiRequestDelayMs`).
- Nouvelles tentatives sur 408, 409, 429, 5xx et 529 (surcharge), en respectant `retry-after` et `x-should-retry`.
- Une réponse `stop_reason: "refusal"` ou `"max_tokens"` est une erreur non retentée, écrite dans `.ai.error.json`.
- Timeout réglé par `aiTimeoutSeconds`.

### Modules
- `main.rs` : options CLI (`--account`, `--agents`, `--force`, `--limit`, `--dry-run`).
- `config.rs` : configuration et valeurs par défaut.
- `agents.rs` : lecture de `AGENTS.md` et construction du schéma strict.
- `client.rs` : appels à l’API Messages de Claude.
- `enrichment.rs` : recherche des bundles, idempotence, construction des prompts, validation, réparation et écriture des résultats.

Un exemple de `AGENTS.md` se trouve dans `docs/AI_ENRICH_AGENTS.example.md`.

## dropbox-filer
Programme asynchrone. Il dépose tout dans une zone d’attente unique : `/<racine>/A_TRAITER/`. Le classement final dans l’arborescence Dropbox se fait ensuite, hors de ce programme ; voir `dropbox-filer/a_traiter_skill.md`.

### Déroulement
1. Obtenir un access token (`auth.rs`), soit directement, soit à partir de l’app key, de l’app secret et du refresh token.
2. Charger `dropbox_uploads.parquet` avec DataFusion et indexer les MD5 déjà envoyés.
3. Repérer les bundles qui ont `<stem>.json`, `<stem>.xml` et `<stem>.ai.json`.
4. Pour chaque bundle :
   1. Normaliser la classification IA (migration de l’ancien format où elle était à la racine).
   2. Construire le plan d’upload : nom final = `proposed_file_name`, extension d’origine réappliquée si besoin, XML compagnon du même nom avec l’extension `.xml`, `<ai-enrich>` en `CDATA` contenant le JSON IA normalisé, année déduite du nom proposé ou de la date d’envoi.
   3. Si le MD5 est déjà dans la table Parquet, ignorer le bundle, même avec `--force`.
   4. Créer les dossiers distants, uploader le document (en session pour les gros fichiers), puis le XML enrichi.
   5. Ajouter une ligne à la table.
5. Écrire la table Parquet si elle a changé (jamais en `--dry-run`).

Pour un bundle `is_email_body`, seul le XML enrichi est uploadé. La table garde le MD5 du `.eml` source et le `content_hash` Dropbox du XML.

En cas d’échec, l’erreur est écrite dans `<stem>.dropbox.error.json` et le bundle suivant est traité. Un échec d’écriture de ce rapport n’arrête pas non plus le traitement. Aucun fichier local n’est supprimé.

### Table `dropbox_uploads.parquet` (`table.rs`)
Toutes les colonnes sont des chaînes `LargeUtf8`. Elles contiennent :
- les identifiants : `md5`, `message_id`, `dropbox_content_hash` ;
- les chemins locaux et Dropbox ;
- la classification : `main_folder`, `sub_folder`, `year_folder` ;
- les résumés et l’importance ;
- le contenu complet du JSON `parse-ia`, du XML et du JSON IA.

La table sert à la fois au dédoublonnage et à l’audit. On peut l’interroger avec DataFusion.

### Modules
- `main.rs` : options CLI (`--account`, `--root`, `--force`, `--limit`, `--dry-run`).
- `config.rs` : configuration et racine Dropbox.
- `auth.rs` : obtention du token OAuth.
- `dropbox.rs` : client HTTP (création de dossiers, upload simple ou en session).
- `filer.rs` : recherche des bundles, plan d’upload, XML enrichi, enregistrement dans la table.
- `table.rs` : lecture et écriture Parquet.
- `utils.rs` : chemins Dropbox, extensions, calcul du `content_hash` Dropbox.

## Principes transverses
- **Idempotence par étape** :
  - `imap-rusty-reader` : index des `Message-ID` ;
  - `parse-ia` : existence du dossier de sortie ;
  - `ai-enrich` : hash des entrées ;
  - `dropbox-filer` : MD5 dans la table Parquet.
- **Erreurs locales** : un email ou un bundle en échec écrit un fichier `*.error.json` ou un log `💣`, sans arrêter le reste du lot.
- **Rien n’est supprimé** : les `.eml`, pièces jointes et métadonnées restent sur disque après le passage dans Dropbox.
- **Logs à emoji** alignés sur le projet Java :

  | Emoji | Signification |
  |---|---|
  | `🚀` / `🏁` | début / fin d’étape |
  | `😎` | information |
  | `💣` | anomalie non bloquante |
  | `🔥` | écriture d’un `.eml` |
  | `🤖` | appel IA |
  | `📦` | upload Dropbox |
