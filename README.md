# Elyze Vote Backend

Backend de vote ultra-léger écrit en Rust. Conçu pour absorber des dizaines de milliers de requêtes par minute sur du matériel minimal.

**Architecture** : les votes sont persistés en SQLite (mode WAL), les compteurs par candidat sont mis en cache en RAM et servis sans aucun accès disque en lecture.

---

## Référence API

### POST `/vote` — Voter, changer ou annuler un vote

L'endpoint gère automatiquement les trois cas :
- **Nouveau vote** → `"voted"`
- **Même candidat à nouveau** → `"unvoted"` (toggle)
- **Candidat différent** → `"changed"`

```bash
curl -X POST http://VOTRE_SERVEUR:3000/vote \
  -H "Content-Type: application/json" \
  -d '{
    "phone_id": "device_abc123",
    "candidate_id": "candidat_42",
    "token": "VOTRE_TOKEN_HMAC"
  }'
```

**Réponse `200 OK` :**
```json
{ "status": "voted" }
{ "status": "unvoted" }
{ "status": "changed" }
```

**Réponses d'erreur :**
```json
{ "error": "invalid token" }        // 401 — HMAC invalide ou expiré
{ "error": "unknown candidate" }    // 404 — candidat non enregistré
{ "error": "missing fields" }       // 400 — champs manquants
```

---

### GET `/votes` — Récupérer tous les compteurs de votes

Servi entièrement depuis la RAM. Zéro accès à la base de données.

```bash
curl http://VOTRE_SERVEUR:3000/votes
```

**Réponse `200 OK` :**
```json
{
  "candidates": [
    { "id": "candidat_42", "count": 1234 },
    { "id": "candidat_07", "count": 987 }
  ]
}
```

---

### GET `/votes/:phone_id` — Récupérer le vote d'un téléphone

Retourne le candidat pour lequel ce téléphone a voté, ou `null` si aucun vote.

```bash
curl http://VOTRE_SERVEUR:3000/votes/device_abc123
```

**Réponse `200 OK` :**
```json
{ "candidate_id": "candidat_42" }
{ "candidate_id": null }
```

---

### GET `/votes/history` — Historique des voix dans le temps

Renvoie l'évolution des compteurs de voix (un instantané périodique, toutes les `SNAPSHOT_INTERVAL_SECS` secondes — 3 fois par jour, soit toutes les 8h, par défaut). Sert à tracer la progression des candidats. Le front envoie les ids des candidats à afficher via `candidate_ids` (séparés par des virgules) ; si le paramètre est absent ou vide, l'historique de tous les candidats est renvoyé.

```bash
curl "http://VOTRE_SERVEUR:3000/votes/history?candidate_ids=candidat_42,candidat_07"
```

**Réponse `200 OK` :**
```json
{
  "history": [
    { "date": 1758000000, "candidate_id": "candidat_42", "votes": 1180 },
    { "date": 1758000000, "candidate_id": "candidat_07", "votes": 950 },
    { "date": 1758000900, "candidate_id": "candidat_42", "votes": 1234 },
    { "date": 1758000900, "candidate_id": "candidat_07", "votes": 987 }
  ]
}
```

- `date` : timestamp Unix (secondes) de l'instantané.
- Les points sont triés par `date` croissant. Le front doit tracer la progression à partir de la première date renvoyée.
- Configurable via `SNAPSHOT_INTERVAL_SECS` (variable d'env, défaut `28800` = 8h, soit 3 instantanés/jour).

---

### POST `/candidates` — Ajouter un candidat *(admin)*

```bash
curl -X POST http://VOTRE_SERVEUR:3000/candidates \
  -H "Content-Type: application/json" \
  -H "X-Admin-Token: VOTRE_ADMIN_TOKEN" \
  -d '{ "id": "candidat_42" }'
```

**Réponse `201 Created` :**
```json
{ "status": "created" }
```

Retourne `200 { "status": "already_exists" }` si l'ID existe déjà.

---

### DELETE `/candidates/:id` — Supprimer un candidat *(admin)*

Supprime le candidat. **Si le candidat a des votes, la requête est refusée** (`409`) : il faut ajouter `?force=true`, qui supprime aussi tous ses votes (cascade, irréversible — une sauvegarde reste dans `backups/`).

> Pour retirer un candidat de l'app, il suffit de le retirer de la liste côté app : le laisser en base ne gêne pas et conserve les votes.

```bash
curl -X DELETE http://VOTRE_SERVEUR:3000/candidates/candidat_42 \
  -H "X-Admin-Token: VOTRE_ADMIN_TOKEN"
```

**Réponse `200 OK` :**
```json
{ "status": "deleted", "votes_deleted": 0 }
```

**Réponse `409 Conflict`** (candidat avec votes, sans `?force=true`) :
```json
{ "error": "candidate has votes", "votes": 42, "hint": "..." }
```

---

### POST `/candidates/:from/merge-into/:to` — Fusionner un candidat dans un autre *(admin)*

Pour un ralliement : tous les votes de `from` sont transférés à `to` (aucun vote perdu), puis `from` est supprimé. Opération en base atomique (une transaction), RAM alignée ensuite. Les anciens instantanés de `/votes/history` ne sont pas réécrits : la courbe de `to` fait un saut à la date de la fusion.

**Prérequis : la coupure manuelle doit être active** (sinon `409 blackout required`), pour qu'aucun vote n'arrive pendant l'opération. Procédure :

```bash
H='X-Admin-Token: VOTRE_ADMIN_TOKEN'
curl -X POST http://VOTRE_SERVEUR:3000/admin/blackout -H "$H" -H "Content-Type: application/json" -d '{"enabled": true}'
curl -X POST http://VOTRE_SERVEUR:3000/candidates/tondelier_marine/merge-into/melenchon_jeanluc -H "$H"
curl -X POST http://VOTRE_SERVEUR:3000/candidates/ruffin_francois/merge-into/melenchon_jeanluc -H "$H"
curl -X POST http://VOTRE_SERVEUR:3000/admin/blackout -H "$H" -H "Content-Type: application/json" -d '{"enabled": false}'
```

**Réponse `200 OK` :**
```json
{ "status": "merged", "from": "tondelier_marine", "to": "melenchon_jeanluc", "votes_moved": 42 }
```

Erreurs : `400` si `from == to`, `404` si l'un des deux candidats n'existe pas, `409` si la coupure n'est pas active.

---

### GET `/status` — État du service

Toujours accessible, y compris pendant une coupure électorale.

```json
{ "blackout": false, "until": null, "manual": false }
```

- `until` : fin de la coupure planifiée en cours (timestamp Unix), `null` si pas de coupure ou coupure manuelle.

---

### POST `/admin/blackout` — Coupure manuelle *(admin)*

```bash
curl -X POST http://VOTRE_SERVEUR:3000/admin/blackout \
  -H "Content-Type: application/json" \
  -H "X-Admin-Token: VOTRE_ADMIN_TOKEN" \
  -d '{ "enabled": true }'
```

Persisté en base : la coupure reste active après un redémarrage, jusqu'à `{ "enabled": false }`.

---

## Coupure électorale

La loi interdit de publier des sondages la veille et le jour de chaque tour. Pendant une coupure, `POST /vote`, `GET /votes`, `GET /votes/history` et `GET /votes/:phone_id` répondent :

```
HTTP/1.1 503 Service Unavailable
Retry-After: <secondes restantes>
{ "error": "election_blackout", "message": "...", "until": 1807387200 }
```

Deux déclencheurs, cumulables :

1. **Planifié** (recommandé) — `BLACKOUT_WINDOWS` dans `.env`, appliqué automatiquement :
   ```
   BLACKOUT_WINDOWS=2027-04-09T00:00:00+02:00/2027-04-11T20:00:00+02:00,2027-04-23T00:00:00+02:00/2027-04-25T20:00:00+02:00
   ```
   Dates d'exemple, à caler sur le décret de convocation. Certains territoires d'outre-mer votent le samedi : démarrer la fenêtre le vendredi couvre leur « veille ». Une valeur mal formée **empêche le démarrage** (volontaire). Les fenêtres planifiées sont affichées dans les logs au démarrage : les vérifier après chaque modification.
2. **Manuel** — `POST /admin/blackout` (ci-dessus), pour une urgence ou un scrutin non planifié.

Les routes admin et `/status` restent accessibles. Les votes existants ne sont ni modifiés ni supprimés.

---

## Génération du token (HMAC)

L'app mobile envoie un token prouvant que la requête provient d'un build légitime.

**Formule :** `HMAC-SHA256(phone_id + ":" + AAAAMMJJ, VOTE_HMAC_SECRET)`

Les tokens sont valides pour aujourd'hui et hier (tolérance de fuseau horaire).

**Générer un token pour tester (bash) :**
```bash
SECRET="votre_vote_hmac_secret"
PHONE_ID="device_abc123"
DATE=$(date +%Y%m%d)

TOKEN=$(printf '%s:%s' "$PHONE_ID" "$DATE" \
  | openssl dgst -sha256 -hmac "$SECRET" \
  | awk '{print $2}')

echo "$TOKEN"
```

**Vote de test complet avec token généré :**
```bash
SECRET="votre_vote_hmac_secret"
PHONE_ID="device_abc123"
DATE=$(date +%Y%m%d)
TOKEN=$(printf '%s:%s' "$PHONE_ID" "$DATE" | openssl dgst -sha256 -hmac "$SECRET" | awk '{print $2}')

curl -X POST http://VOTRE_SERVEUR:3000/vote \
  -H "Content-Type: application/json" \
  -d "{\"phone_id\":\"$PHONE_ID\",\"candidate_id\":\"candidat_42\",\"token\":\"$TOKEN\"}"
```

**App mobile (pseudocode) :**
```
secret = BuildConfig.HMAC_SECRET   // depuis local.properties (gitignorée)
date   = aujourdhui().format("AAAAMMJJ")
token  = HMAC_SHA256(phone_id + ":" + date, secret)
```

> En développement local, mettre `VOTE_HMAC_SECRET=DISABLED` pour désactiver la validation.

---

## Déploiement sur OVH

### 1. Prérequis sur votre machine locale

```bash
# Installer Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Ajouter la cible musl Linux pour un binaire statique
rustup target add x86_64-unknown-linux-musl

# macOS uniquement : installer le cross-compilateur musl
brew install FiloSottile/musl-cross/musl-cross
```

### 2. Compiler un binaire statique

```bash
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc \
  cargo build --release --target x86_64-unknown-linux-musl

# Binaire : target/x86_64-unknown-linux-musl/release/elyze-vote
```

> **Alternative — compiler directement sur le serveur** (plus simple, pas de cross-compilation) :
> ```bash
> # Sur le serveur OVH
> curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
> source "$HOME/.cargo/env"
> git clone https://github.com/VOTRE_ORG/elyze-backend.git
> cd elyze-backend
> cargo build --release
> # Binaire : target/release/elyze-vote
> ```

### 3. Copier les fichiers sur le serveur

```bash
ssh user@VOTRE_SERVEUR "sudo mkdir -p /opt/elyze && sudo chown user:user /opt/elyze"

scp target/x86_64-unknown-linux-musl/release/elyze-vote user@VOTRE_SERVEUR:/opt/elyze/

ssh user@VOTRE_SERVEUR "chmod +x /opt/elyze/elyze-vote"
```

### 4. Créer le fichier `.env` sur le serveur

```bash
ssh user@VOTRE_SERVEUR
cd /opt/elyze

HMAC_SECRET=$(openssl rand -hex 32)
ADMIN_TOKEN=$(openssl rand -hex 24)

cat > .env << EOF
VOTE_HMAC_SECRET=${HMAC_SECRET}
ADMIN_TOKEN=${ADMIN_TOKEN}
DATABASE_URL=sqlite:///opt/elyze/votes.db
LISTEN_ADDR=0.0.0.0:3000
RUST_LOG=info
EOF

chmod 600 .env

echo "=== SAUVEGARDER CES VALEURS ==="
echo "HMAC_SECRET: $HMAC_SECRET"
echo "ADMIN_TOKEN: $ADMIN_TOKEN"
```

**Notez les secrets affichés — vous ne les reverrez plus.**

### 5. Service systemd

```bash
sudo tee /etc/systemd/system/elyze-vote.service > /dev/null << 'EOF'
[Unit]
Description=Elyze Vote Backend
After=network.target

[Service]
Type=simple
User=www-data
Group=www-data
WorkingDirectory=/opt/elyze
EnvironmentFile=/opt/elyze/.env
ExecStart=/opt/elyze/elyze-vote
Restart=always
RestartSec=5
MemoryMax=256M
CPUQuota=80%
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ReadWritePaths=/opt/elyze

[Install]
WantedBy=multi-user.target
EOF

sudo systemctl daemon-reload
sudo systemctl enable elyze-vote
sudo systemctl start elyze-vote
sudo systemctl status elyze-vote
```

### 6. Consulter les logs

```bash
journalctl -u elyze-vote -f
```

### 7. (Optionnel) Reverse proxy Nginx

```nginx
server {
    listen 80;
    server_name votredomaine.com;

    location / {
        proxy_pass http://127.0.0.1:3000;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
    }
}
```

### 8. Mettre à jour le binaire (sans perte de données)

```bash
# En local : compiler
cargo build --release --target x86_64-unknown-linux-musl

# Envoyer sous un autre nom, puis remplacer d'un coup (le binaire en cours n'est jamais écrasé à moitié)
scp target/x86_64-unknown-linux-musl/release/elyze-vote user@VOTRE_SERVEUR:/opt/elyze/elyze-vote.new
ssh user@VOTRE_SERVEUR "chmod +x /opt/elyze/elyze-vote.new && mv /opt/elyze/elyze-vote.new /opt/elyze/elyze-vote && sudo systemctl restart elyze-vote"

# Vérifier
ssh user@VOTRE_SERVEUR "journalctl -u elyze-vote -n 20 --no-pager"
```

Ce que fait le serveur pour ne rien perdre :

- **Arrêt propre** : sur `systemctl stop/restart` (SIGTERM), il termine les requêtes en cours puis écrit en base les votes encore en file d'attente avant de quitter (log « Arrêt propre terminé »).
- **Sauvegarde au démarrage** : chaque redémarrage — donc chaque mise à jour — crée `backups/votes-<date>-startup.db` *avant* les migrations.
- **Sauvegardes périodiques** : toutes les 6 h (`BACKUP_INTERVAL_SECS`), 30 conservées (`BACKUP_KEEP`).
- **Écriture en échec** : les votes sont remis en file et réessayés, au lieu d'être perdus.
- **Migrations additives uniquement** (`CREATE TABLE IF NOT EXISTS`) : une mise à jour ne recrée jamais une table existante.

À ne jamais faire dans `/opt/elyze` :

- supprimer ou écraser `votes.db`, `votes.db-wal`, `votes.db-shm` (les trois vont ensemble tant que le serveur tourne) ;
- `git clean -x` (efface les fichiers ignorés, dont la base) ;
- copier `votes.db` avec `cp` pendant que le serveur tourne pour la « sauvegarder » : utiliser les fichiers de `backups/`.

### 9. Sauvegardes hors serveur et restauration

Les sauvegardes de `backups/` sont sur la même machine : si le VPS est perdu, elles le sont aussi. Les rapatrier régulièrement (ex. cron sur une autre machine) :

```bash
rsync -a user@VOTRE_SERVEUR:/opt/elyze/backups/ ~/elyze-backups/
```

Restaurer une sauvegarde :

```bash
sudo systemctl stop elyze-vote
cd /opt/elyze
mkdir -p before-restore && mv votes.db votes.db-wal votes.db-shm before-restore/ 2>/dev/null
cp backups/votes-AAAAMMJJ-HHMMSS-auto.db votes.db
sudo chown www-data:www-data votes.db
sudo systemctl start elyze-vote
```

---

## Développement local

```bash
git clone https://github.com/VOTRE_ORG/elyze-backend.git
cd elyze-backend

cp .env.example .env
# Dans .env, configurer :
#   VOTE_HMAC_SECRET=DISABLED   ← désactive la validation du token
#   ADMIN_TOKEN=dev_token

cargo run
```

Lancer les tests :
```bash
cargo test
```

---

## Performances

| Opération | Latence | Notes |
|---|---|---|
| `GET /votes` | ~1 µs | Pure RAM, zéro DB |
| `POST /vote` | < 1 ms | Un write SQLite WAL |

- SQLite WAL : ~50k écritures/sec sur un SSD basique
- Taille du binaire : ~5 Mo strippé
- RAM au repos : < 10 Mo
- Les compteurs survivent aux redémarrages — rechargés depuis la DB au boot

---

## Sécurité

- **Token HMAC** : chaque vote doit inclure un token prouvant qu'il provient d'un build signé. Le secret n'est jamais dans le code source — injecté à l'exécution via variable d'environnement.
- **Token admin** : la gestion des candidats nécessite le header `X-Admin-Token`.
- **Aucun secret dans le code** : `.env` est gitignorée. Les contributeurs génèrent leurs propres clés depuis `.env.example`.
- **Injection SQL** : toutes les requêtes utilisent des bindings paramétrés (`sqlx`).

---

## Licence

Open source. Voir LICENSE.
