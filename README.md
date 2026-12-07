# Software IA Container

> Plateforme locale et modulaire pour orchestrer des modèles d'IA, des tools, des skills et des environnements d'exécution.

**Statut :** Core Rust publié, avec registre de composants, API locale en lecture seule, politique de permissions, adaptateur Docker initial et gestionnaire d'installation locale des composants. L'orchestration complète et l'interface restent en développement.

## Vision

Software IA Container (SIC) vise à fournir une interface et un moteur uniques permettant à chacun de composer son propre environnement IA : choisir le ou les modèles, ajouter les outils et skills de son choix, puis les exécuter dans l'environnement adapté.

Le logiciel ne doit imposer ni fournisseur d'IA, ni modèle, ni catalogue d'outils. Il doit pouvoir évoluer d'une installation personnelle à une plateforme extensible utilisable par d'autres personnes.

Le principe est de garder le **noyau et l'interface disponibles**, tout en démarrant les modèles, outils et environnements de travail uniquement lorsqu'ils sont nécessaires. La conteneurisation est privilégiée pour l'isolation, mais elle n'est pas une obligation universelle : le système choisit parmi plusieurs moteurs d'exécution selon les besoins et les capacités du composant.

## Objectifs

- **Généraliste :** prendre en charge différents modèles, fournisseurs, tools et skills.
- **Local-first :** fonctionner localement autant que possible ; les services distants restent des intégrations explicites.
- **Modulaire :** ajouter, retirer ou remplacer un composant sans réécrire le noyau.
- **À la demande :** démarrer et arrêter les composants indépendamment.
- **Sécurisé :** appliquer le principe du moindre privilège, isoler les tâches et demander une autorisation pour les opérations sensibles.
- **Efficace :** tenir compte de la RAM, de la VRAM, du CPU, du stockage et de la disponibilité des accélérateurs.
- **Extensible :** permettre à la communauté de créer et partager des connecteurs et des extensions.

## Architecture cible

```text
                  Interface locale (web)
                          |
                     API locale
                          |
                  Core / Orchestrateur
                         Rust
                          |
       +-----------------+-------------------+
       |                 |                   |
  Registre &         Gestionnaire         Gestionnaire
  catalogue          de modèles           d'exécution
       |                 |                   |
       |          +------+-------+      +----+----------------+
       |          |              |      |         |            |
       |       IA locale      IA distante Docker/Podman   Processus/VM
       |       à la demande   connecteur   conteneurs     si nécessaire
       |                                      |
       +----------------------+---------------+
                              |
                      Tools et Skills
                    connecteurs / plugins
```

Ce schéma décrit les responsabilités logiques. Il ne signifie pas que chaque bloc doit être un processus ou un conteneur distinct : le découpage réel sera guidé par la sécurité, la fiabilité et le coût d'exécution.

### 1. Interface utilisateur

Une interface web locale doit fournir :

- un espace de conversation et la sélection du modèle ;
- la sélection et la gestion des tools et skills disponibles ;
- un tableau de bord des composants actifs ;
- le contrôle du démarrage, de l'arrêt et du redémarrage ;
- la visualisation de la consommation CPU, RAM, VRAM et stockage ;
- la configuration des permissions, connexions et paramètres.

L'interface ne doit pas dépendre de la présence d'un modèle en cours d'exécution. Elle reste utilisable lorsque tous les modèles sont arrêtés.

### 2. Core et orchestration

Le noyau est envisagé en **Rust**. Il constitue le plan de contrôle de l'application et prend en charge :

- l'API locale et les échanges avec l'interface ;
- les conversations, le contexte et le routage des requêtes ;
- le registre des modèles, tools, skills et runtimes ;
- le cycle de vie des composants (installation, préparation, démarrage, arrêt, santé) ;
- la résolution des dépendances et la planification des tâches ;
- les autorisations, validations et journaux d'audit ;
- la supervision des ressources et la gestion des erreurs.

Le noyau doit rester léger. Les traitements lourds sont délégués aux services et composants concernés.

### 3. Modèles et moteurs d'inférence

L'utilisateur doit pouvoir choisir librement son modèle et son moteur d'inférence, dans la limite de la compatibilité matérielle et logicielle.

Exemples possibles, non imposés :

- modèles : Qwen, Llama, Mistral et autres modèles compatibles ;
- moteurs locaux : llama.cpp, Ollama, vLLM ou un serveur exposant une API compatible ;
- fournisseurs distants : connecteurs configurés explicitement par l'utilisateur.

Une couche d'adaptation commune doit masquer autant que possible les différences entre les API des moteurs. Les capacités spécifiques (vision, outils, embeddings, contexte, streaming) doivent être déclarées et vérifiées plutôt que supposées.

Un modèle local est un service indépendant : il peut être chargé à la demande, arrêté pour libérer la mémoire et remplacé sans modifier le noyau. Un modèle distant ne nécessite pas de conteneur local.

### 4. Tools, skills et plugins

SIC distingue trois concepts :

| Type | Rôle |
|---|---|
| **Tool** | Fonction exécutable qui réalise une action : appeler une API, manipuler un dépôt, lancer une commande dans un environnement autorisé, etc. |
| **Skill** | Description structurée d'une capacité, d'instructions et d'un workflow. Un skill peut faire appel à un ou plusieurs tools. |
| **Plugin / intégration** | Paquet qui rend une capacité disponible à SIC : manifeste, configuration, adaptateur, dépendances et éventuellement tools ou skills. |

Un skill n'est pas nécessairement un programme. Il peut être constitué d'instructions et de références vers des tools. Inversement, un tool peut être partagé par plusieurs skills.

Le système doit proposer un catalogue extensible, sans imposer de liste prédéfinie. Exemples de composants qui pourraient être intégrés :

- **ARTEX** : intégration d'un outil spécialisé dans un environnement dédié ;
- **Exegol** : environnement de cybersécurité conteneurisé ;
- **GitHub** : consultation et opérations autorisées sur des dépôts ;
- **Terminal** : exécution dans un environnement contrôlé ;
- **VMware** : gestion d'environnements virtuels via une intégration dédiée ;
- **Visual Studio Code** : intégration au workflow de développement.

Ces exemples ne sont ni des dépendances obligatoires ni des composants déjà intégrés. Les outils déjà fournis par un environnement (par exemple Exegol) ne doivent pas être dupliqués inutilement dans d'autres images.

### 5. Runtimes : une approche hybride

Le logiciel doit s'appuyer sur une couche d'abstraction pour sélectionner le runtime adapté à chaque composant.

| Runtime | Utilisation envisagée |
|---|---|
| **Docker** | Runtime conteneur privilégié ; premier adaptateur Rust disponible. |
| **Podman** | Alternative compatible lorsque l'environnement le permet. |
| **Processus natif** | Pour les composants qui nécessitent un accès local ou ne disposent pas d'une image adaptée ; soumis à des permissions plus strictes. |
| **Machine virtuelle** | Pour les environnements nécessitant une isolation système renforcée ou un OS différent. |
| **Service distant** | Pour les API et modèles hébergés hors de la machine. |

Le noyau ne doit pas dépendre directement d'un seul moteur. Des adaptateurs de runtime exposent un cycle de vie commun, tout en conservant les particularités de chaque technologie.

**Choix par défaut :** conteneur lorsque c'est pertinent ; processus natif uniquement si nécessaire et explicitement autorisé ; VM pour les cas où une isolation système est justifiée. Le choix du runtime et ses limites doivent être visibles par l'utilisateur.

### 6. Manifeste de composant

Chaque plugin ou composant installable devra déclarer ses informations dans un manifeste versionné (format à finaliser, YAML ou JSON).

Le manifeste pourra notamment décrire :

- identifiant stable, nom, version, description et éditeur ;
- type de composant et compatibilités ;
- runtime requis et configuration de lancement ;
- dépendances et ressources nécessaires ;
- ports et interfaces exposés ;
- tools et skills fournis ;
- permissions demandées et accès aux données ;
- dépendances vers d'autres composants, déclarées par identifiant ;
- contrôles de santé, conditions d'arrêt et paramètres configurables.

Le manifeste est une déclaration, pas une preuve de confiance. Les permissions devront être vérifiées par le noyau et confirmées par l'utilisateur lorsque nécessaire. Les composants tiers devront être considérés comme non fiables par défaut.

### 7. Cycle de vie d'une tâche

1. L'utilisateur envoie une demande et choisit, si besoin, un modèle, un tool ou un skill.
2. Le noyau vérifie les capacités disponibles et les permissions associées.
3. Il résout les dépendances et choisit le runtime compatible.
4. Il prépare puis démarre uniquement les composants nécessaires.
5. Le modèle peut demander l'utilisation d'un tool ; le noyau valide l'appel avant exécution.
6. Le résultat est contrôlé puis transmis au modèle et à l'interface.
7. Les composants temporaires sont arrêtés selon leur politique de cycle de vie.

Les actions sensibles (écriture de fichiers, commandes, accès réseau, opérations sur des dépôts ou machines virtuelles) doivent pouvoir nécessiter une confirmation explicite. Le modèle ne doit jamais pouvoir s'accorder lui-même de nouvelles permissions.

## Sécurité et isolation

La sécurité doit être conçue dans le noyau dès le départ :

- principe du moindre privilège pour chaque composant ;
- aucun accès général implicite au système de fichiers, au réseau ou à la session de l'hôte ;
- volumes, dossiers, ports et périphériques explicitement autorisés ;
- séparation des secrets et transmission contrôlée aux composants qui en ont besoin ;
- authentification de l'API locale et protection contre les requêtes provenant de sites non autorisés ;
- validation des paramètres avant exécution et limites de ressources ;
- journalisation des actions et possibilité d'interrompre une tâche ;
- images et extensions identifiées par version, avec provenance vérifiable lorsque possible.

Un conteneur améliore l'isolation mais ne constitue pas à lui seul une frontière de sécurité absolue. Les processus natifs présentent une surface d'accès plus importante ; ils doivent donc être désactivés par défaut ou accompagnés d'autorisations explicites et d'un périmètre d'exécution restreint. Les secrets ne doivent pas être inscrits en clair dans les manifestes ou les journaux.

## Gestion des ressources

Le gestionnaire doit pouvoir prendre en compte :

- RAM et mémoire vidéo disponibles ;
- charge CPU et nombre de threads ;
- accélérateurs compatibles ;
- espace disque et stockage des modèles ;
- nombre de composants actifs et priorités d'exécution.

L'utilisateur doit pouvoir fixer des limites et arrêter rapidement un modèle ou un outil. Le déchargement d'un modèle doit libérer les ressources qu'il utilise autant que le permet son moteur d'inférence.

## État du projet

Le dépôt contient désormais un premier socle technique. Les technologies et intégrations non marquées comme implémentées restent des pistes d'architecture, pas des fonctionnalités disponibles.

| Élément | État |
|---|---|
| Vision et architecture générale | En conception |
| Core Rust et API locale | API loopback et registre en lecture seule |
| Politique de permissions | Grants explicites séparés des permissions demandées par les manifestes |
| Adaptateur Docker | Détection, liste des conteneurs et start/stop protégés par permission (non exposés par HTTP) |
| Interface utilisateur | À développer |
| Registre et manifeste de plugins | Schéma `sic/v1`, découverte locale et dépendances déclarées |
| Gestionnaire de composants | Installation locale contrôlée, liste, ordre des dépendances et désinstallation protégée |
| Abstraction des runtimes | Contrat initial défini |
| Orchestration Docker | Adaptateur CLI initial ; durcissement et tests d'intégration à venir |
| Adaptateurs Podman / natif / VM | À étudier et développer progressivement |
| Adaptateurs de modèles | À définir |
| Système de tools et skills | À spécifier |
| Permissions et isolation | Premier mécanisme de grants explicites ; sandboxing et politique complète à développer |
| Gestion des ressources | À développer |
| Tests, documentation et exemples | Tests unitaires initiaux, CI, documentation et exemple de skill ajoutés |

Le premier socle peut être compilé avec Rust stable : `cargo check --workspace` puis `cargo test --workspace`. Depuis la racine du dépôt, `cargo run -p sic-core` démarre l'API sur `http://127.0.0.1:4317`. Les manifestes sont découverts dans les sous-dossiers de `./components` (fichier `component.yaml`). Le dossier d'exemple `examples/hello-skill` illustre le format, mais n'est pas chargé automatiquement. Le `ComponentManager` peut installer un dossier de package local contenant `component.yaml` ; il vérifie ses dépendances et copie le package sans exécuter son code. Les packages sont limités à 2 048 fichiers et 256 MiB et les liens symboliques sont refusés. Des commandes CLI sont disponibles : `cargo run -p sic-core -- components list`, `cargo run -p sic-core -- components install <dossier-package>`, `cargo run -p sic-core -- components uninstall <id>` et `cargo run -p sic-core -- components order`.

Endpoints initiaux : `GET /health` et `GET /v1/components`. Le module Docker peut détecter le moteur, lister les conteneurs et démarrer/arrêter un conteneur par identifiant. Ces opérations ne sont pas exposées par l'API HTTP à ce stade. Les méthodes de cycle de vie exigent un `PermissionSet` explicitement accordé ; les permissions déclarées dans un manifeste ne sont jamais accordées automatiquement.

## Feuille de route envisagée

1. Stabiliser les interfaces internes et les modèles de données.
2. Étendre le gestionnaire de composants à des sources de paquets vérifiées.
3. Définir la configuration d'exécution et les valeurs sûres par défaut des conteneurs.
4. Exposer les opérations de gestion via une API protégée.
5. Ajouter un premier adaptateur de modèle et une interface de conversation.
6. Développer l'exécution contrôlée des tools et la résolution des skills.
7. Ajouter la gestion des ressources, les journaux et les confirmations.
8. Étendre progressivement aux autres runtimes et intégrations.
9. Publier des exemples, tests et documentation pour les contributeurs.

## Contribution

Les retours sur l'architecture, les propositions de plugins et les contributions seront les bienvenus. Les conventions de développement et les modalités de contribution seront précisées avec la première base fonctionnelle.

## Licence

La licence sera définie avant la publication de la première version du code.
