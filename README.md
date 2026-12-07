# Software IA Container

> Projet personnel visant à créer un environnement d'assistance IA local, modulaire et conteneurisé.

**Statut :** conception et préparation de l'architecture. Le dépôt ne contient pas encore d'implémentation fonctionnelle.

## Présentation

Software IA Container a pour objectif de réunir, dans une interface locale unique, un modèle d'IA exécuté sur la machine et plusieurs outils spécialisés. L'ensemble doit être pilotable depuis une interface web locale, sans dépendre de LM Studio ou d'AnythingLLM.

Le principe central est de séparer le cœur de l'application des composants coûteux ou spécialisés :

- le cœur (interface et backend) reste actif ;
- le modèle d'IA et les outils sont démarrés uniquement lorsqu'ils sont nécessaires ;
- chaque composant dispose de son propre environnement isolé ;
- l'utilisateur garde le contrôle sur les composants actifs et leurs permissions.

Le projet est pensé pour fonctionner localement, avec un accès Internet et GitHub lorsque cela est nécessaire, mais sans accès général et implicite aux fichiers ou à la session de l'hôte.

## Architecture envisagée

\`\`\`text
                         Interface web locale
                                  |
                                  v
                      Cœur applicatif (Rust)
                    API / orchestration / droits
                                  |
                +-----------------+-----------------+
                |                 |                 |
                v                 v                 v
          Service IA         Gestionnaire       Gestionnaire
          (à la demande)     de conteneurs      des intégrations
                |                 |                 |
                v                 |          +------+------+
          Modèle local            |          |      |      |
          ex. Qwen 27B            |          v      v      v
                                  |        ARTEX  Exegol  VMware
                                  |                       |
                                  +-----------------------+
                                      outils isolés
\`\`\`

Ce schéma représente une cible d'architecture, pas un état déjà implémenté.

### 1. Cœur applicatif

Le cœur est prévu en **Rust**. Il doit rester lancé en arrière-plan au démarrage de la machine et assurer notamment :

- l'API locale et la communication avec l'interface ;
- la gestion des conversations et de leur contexte ;
- l'orchestration des conteneurs ;
- le contrôle des permissions avant l'utilisation d'un outil ;
- le suivi de l'état des services et des ressources ;
- la communication avec les intégrations externes autorisées.

### 2. Interface

Une interface web légère, accessible depuis la machine locale, doit permettre de :

- discuter avec le modèle ;
- activer ou arrêter le modèle depuis la barre d'état ;
- sélectionner des outils ou intégrations depuis le chat ;
- consulter les services actifs et leur consommation ;
- gérer les paramètres et les autorisations.

L'interface et le backend doivent rester disponibles même lorsque le modèle est arrêté.

### 3. Modèle d'IA local

Le modèle est prévu dans un conteneur séparé et doit pouvoir être démarré ou arrêté indépendamment du cœur applicatif.

Le premier objectif évoqué est un modèle de la famille **Qwen autour de 27B**, sous réserve des tests de performances et de compatibilité avec le matériel disponible.

L'arrêt du service IA doit libérer les ressources lorsque celles-ci sont nécessaires à d'autres usages, notamment en jeu.

### 4. Outils et intégrations

Les outils ne doivent pas tourner en permanence. Ils seront lancés à la demande, après validation des permissions par le backend.

Intégrations envisagées :

- **ARTEX** : adaptation du projet pour l'exposer comme outil utilisable par l'assistant, dans un conteneur dédié ;
- **Exegol** : environnement d'outils de cybersécurité isolé, démarré uniquement lorsqu'il est requis ;
- **Terminal** : exécution de tâches dans un environnement contrôlé ;
- **VMware** : intégration permettant à terme de créer, modifier, configurer et gérer des machines virtuelles ;
- **GitHub** : accès aux dépôts et opérations autorisées ;
- **Visual Studio Code** : intégration envisagée au workflow de développement.

Les outils disponibles dans Exegol n'ont pas vocation à être réinstallés individuellement dans des conteneurs séparés lorsqu'ils sont déjà fournis par cet environnement.

### 5. Cycle d'utilisation d'un outil

1. L'utilisateur sélectionne un outil depuis l'interface.
2. Le backend vérifie que l'action est autorisée.
3. Le conteneur ou service requis est démarré si nécessaire.
4. La tâche est exécutée dans l'environnement prévu.
5. Le résultat est renvoyé dans la conversation.
6. Le service peut être arrêté lorsqu'il n'est plus utile.

## Principes de conception

- **Local-first :** l'application est conçue pour fonctionner sur la machine de l'utilisateur.
- **Modularité :** le cœur, le modèle et les outils sont séparés.
- **Démarrage à la demande :** les composants gourmands ou spécialisés ne restent pas actifs inutilement.
- **Isolation :** les outils s'exécutent dans des environnements distincts.
- **Permissions explicites :** aucune intégration ne doit obtenir automatiquement un accès général à l'hôte.
- **Maîtrise des ressources :** l'utilisateur doit pouvoir arrêter rapidement le modèle et les outils.
- **Évolutivité :** de nouveaux modèles et outils pourront être ajoutés sans reconstruire toute l'application.

## État du projet

Le dépôt sert actuellement de base publique pour documenter le projet et son architecture cible.

| Élément | État |
|---|---|
| Définition de l'architecture | En conception |
| Cœur applicatif Rust | À développer |
| Interface locale | À développer |
| Orchestration Docker | À développer |
| Conteneur du modèle local | À définir et intégrer |
| Intégration ARTEX | À adapter |
| Intégration Exegol | À intégrer |
| Intégration VMware | À développer |
| Gestion des permissions | À concevoir et développer |
| Tests et documentation technique | À venir |

Aucune commande d'installation ou de lancement n'est fournie pour le moment : le projet n'est pas encore prêt à être exécuté.

## Contribution

Le code et les modalités de contribution seront précisés lorsque la première base fonctionnelle sera publiée. En attendant, les retours sur l'architecture et les idées d'amélioration sont les bienvenus via les issues GitHub.

## Licence

La licence sera définie avant la publication de la première version du code.
