# oci-arm-auto

Oracle Cloud ka **Always Free ARM VPS** (`VM.Standard.A1.Flex`, **2 OCPU / 12 GB RAM / 140 GB disk / Ubuntu**) apne aap launch karne ka script. Oracle bolta rehta hai *"Out of host capacity"*, ye script dheere-dheere aur safe tareeke se baar baar try karta hai jab tak capacity mil na jaye. Instance mil jaye to ruk jata hai.

Ye [deeplabua/oci-arm-catcher](https://github.com/deeplabua/oci-arm-catcher) (MIT) ka review kiya hua, fix + slim kiya hua fork hai. Ek single binary hai, OCI CLI ya Python ki zarurat nahi.

## Safety: script account ke saath kya karta hai

Ye sirf wahi `LaunchInstance` API call karta hai jo Oracle console "Create" dabane pe karta hai. Rate bahut kam rakha hai:

| Cheez | Behaviour |
|---|---|
| Delay | Har attempt ke beech **~3 min, random ±25%** (135-225 s). Fixed beat nahi. |
| Minimum | **60 s se kam kabhi nahi**. `RETRY_INTERVAL=10` likhoge to script start hi nahi hoga. |
| 429 / 5xx / network error | Wait **double hota jata hai** (max 30 min), `Retry-After` header ka bhi respect. |
| Size guard | **2 OCPU / 12 GB / 200 GB se upar refuse** (warna pay-as-you-go account pe bill aa sakta hai). |
| Duplicate guard | Start se pehle instances list karta hai. Pehle se A1 instance hai (ya same naam ka) to **kuch launch nahi karta**. |
| Ek hi copy | Lock file: ek machine pe do copy chalane se request rate double ho jata, isliye refuse. |
| Real error pe stop | Bad OCID, auth fail, `LimitExceeded` jaise 4xx pe **turant ruk jata hai**, loop nahi karta. |
| Duplicate instance se bachav | Network error pe **wahi request, wahi retry-token** dobara bhejta hai, to Oracle ek hi instance banata hai. |
| Padh na sake wala success reply | Ruk jata hai aur bolta hai "console check karo", kyunki instance ban chuka ho sakta hai. |
| Phone-home | Original ka "update check" (GitHub pe request) aur desktop notification **hata diye**. Network sirf Oracle ko (aur optional Telegram ko). |

Phir bhi: Oracle free accounts pe apna discretion rakhta hai, koi script 100% guarantee nahi de sakta. Isliye neeche ke rules follow karo.

**Rules**
1. **Sirf ek machine pe chalao** (laptop *ya* VPS, dono pe ek saath nahi).
2. Interval kam mat karo. Capacity ke liye 3 min kaafi hai.
3. API key sirf `.env` / `chmod 600` file me. Chat ya git me kabhi nahi.
4. Script chalne se pehle account ka **home region** pata hona chahiye. Always Free sirf wahin banta hai.

## Setup

### 1. Oracle console me (ek baar)
- **API key**: profile icon → *My profile* → *API keys* → *Add API key* → *Generate API key pair* → private key download karo → *Add*. Jo "Configuration file preview" dikhe usme se `user`, `tenancy`, `fingerprint`, `region` copy karo.
- **Network**: *Networking → Virtual Cloud Networks → Start VCN Wizard → Create VCN with Internet Connectivity*. (Public subnet chahiye.)
- Key ko server pe rakho: `mkdir -p ~/.oci && mv oci_api_key.pem ~/.oci/ && chmod 600 ~/.oci/oci_api_key.pem`

### 2. Binary lena
Option A: GitHub pe *Actions → Build binaries → Run workflow*, phir artifact download karo (Linux/Windows/macOS).
Option B: source se (Rust chahiye, [rustup.rs](https://rustup.rs)):
```bash
git clone https://github.com/tejjasdev/oci-arm-auto.git && cd oci-arm-auto
cargo build --release
cp target/release/oci-arm-catcher .
```

### 3. `.env`
```bash
cp .env.example .env && chmod 600 .env
nano .env            # OCI_USER, OCI_TENANCY, OCI_FINGERPRINT, OCI_REGION, OCI_KEY_FILE bharo
./oci-arm-catcher check          # keys sahi hain? (read-only)
./oci-arm-catcher discover       # COMPARTMENT_ID, AD, SUBNET_ID, IMAGE_ID print karta hai (read-only)
```
`discover` ka output `.env` me paste karo. Image me latest **non-minimal Ubuntu (ARM)** chunta hai (alternatives comment me). Specific version chahiye: `./oci-arm-catcher discover --os-version 24.04`.

SSH key chahiye to: `ssh-keygen -t ed25519` aur `SSH_KEY_FILE` me `.pub` file ka path do.

### 4. Chalao
```bash
./oci-arm-catcher
```
Aise dikhega:
```
Pre-flight OK: 0 A1 instance(s) in this compartment, room for the new one.
[2026-12-20 07:01:12Z +00:00:00] Attempt #1  (Abcd:AP-MUMBAI-1-AD-1)
  -> InternalError: Out of host capacity. (HTTP 500)  [no capacity yet, next try in 2m44s]
```
Band terminal pe chalane ke liye: `tmux new -s oci` ke andar chalao, ya systemd (`deploy/oci-arm-catcher.service`, upar comments me steps hain). systemd unit crash pe 5 min baad restart karta hai, lekin real error (exit 1/2) pe **restart nahi** karta, warna wahi galat request baar baar jati.

Instance mil jaye to Console link print hota hai (public IP RUNNING hone ke 1-2 min baad us page pe dikhta hai) aur script exit 0 ke saath band ho jata hai. Login: `ssh -i ~/.ssh/id_ed25519 ubuntu@<public-ip>`.

**Optional Telegram alert**: `.env` me `TELEGRAM_BOT_TOKEN` + `TELEGRAM_CHAT_ID` daalo. Instance milne pe ya script ruk jane pe message aata hai. Bina iske sirf log/console.

## Instance milne ke baad dhyan rakho
- **Idle reclaim**: 7 din tak CPU (95th percentile), network aur (A1 pe) memory teeno 20% se neeche rahe to Oracle free instance reclaim kar sakta hai. Kuch real kaam chalate raho.
- **Storage**: free block storage total 200 GB hai (boot + block volumes milake). 140 GB boot ke baad 60 GB bachta hai. Har AMD micro VM ka minimum boot volume ~47 GB hai, to ek micro aa jayega, **do nahi** (140 + 47 + 47 > 200).
- **Boot volume ka backup** aur Oracle console me **Budget alert ($1)** laga lo.
- Free A1 allowance 15 June 2026 se **2 OCPU / 12 GB total** hai (pehle 4 / 24). Isliye script iske upar jane nahi deta.

## Settings (`.env`)
Sab kuch `.env.example` me comments ke saath hai. Precedence: command-line flag > environment variable > `.env`.

| Setting | Default | Note |
|---|---|---|
| `OCPUS` / `MEMORY_GB` | 2 / 12 | upar nahi ja sakte |
| `BOOT_VOLUME_GB` | 140 | 47-200 |
| `RETRY_INTERVAL` | 180 | minimum 60 |
| `MAX_ATTEMPTS` | koi limit nahi | |
| `ALLOW_OVER_FREE_LIMIT` | off | sirf pay-as-you-go pe, jaan-boojh ke |

Exit codes: `0` instance bana / check pass, `1` Oracle ne hamesha ke liye mana kiya ya duplicate mila, `2` galat settings ya doosri copy chal rahi hai.

## Bina asli account ke test
`dev/mock_oci.py` ek nakli Oracle server hai (signature check nahi karta):
```bash
python3 dev/mock_oci.py 8799 "capacity,429,ok" &
OCI_ARM_CATCHER_ENDPOINT=http://127.0.0.1:8799 ./oci-arm-catcher
```
Script ke steps: `capacity` (Out of host capacity), `429`, `limit` (LimitExceeded), `garbage`, `ok`. `MOCK_EXISTING=1` ek purana A1 instance dikhata hai (duplicate guard test).

`cargo test --workspace` unit tests chalata hai.

## Original se kya badla (v0.2.0)
- Delay: fixed 300 s → jitter + 60 s floor + 429/5xx/network pe exponential backoff (`Retry-After` ke saath).
- `.env` se API credentials (`OCI_*`), `~/.oci/config` ab optional. Key file permission loose ho to warning.
- 2/12/200 GB limit guard, duplicate/already-exists pre-flight, single-instance lock.
- Bug fix: 200 OK mila lekin body padh nahi payi → pehle ye "network error" maan ke **wahi request hamesha ke liye dohraata tha** (instance ban chuka hota to bhi). Ab turant ruk ke console check karne ko bolta hai.
- `discover`: Minimal/GPU image skip, highest OS version chunta hai.
- Hataya: update-checker, desktop notifications, legacy bash/PowerShell scripts, Homebrew/crates.io release setup, demo GIFs.
- Joda: optional Telegram alert, UTC timestamps in logs, `opc-request-id` error me, systemd unit.

## License
MIT. Original © oci-arm-catcher contributors, dekho [LICENSE](LICENSE).
