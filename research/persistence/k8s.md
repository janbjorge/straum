# Where a containerized process can keep a state file across restarts

Scope: Kubernetes (with AKS), Docker Compose and Amazon ECS Fargate, with a
read-only root filesystem. This file is research only. I fetched the sources
on 2026-12-07.

Tags: **R** = I read it in the fetched primary source. **U** = not verified
(search snippet, third party or memory). **I** = my inference.

The Kubernetes doc citations point to kubernetes/website commit
`1a529eb007f229af0261883815156abdab496655` (the pages on
kubernetes.io come from these files). I fetched the vendor pages
(docs.docker.com, docs.aws.amazon.com, learn.microsoft.com, man7.org) live.
These pages do not have versions. The quotes are verbatim from the fetched
HTML text.

---

## 1. emptyDir

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.1 | Kubernetes creates emptyDir when it puts the Pod on a node. It deletes emptyDir when the Pod leaves the node, for any reason. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L89-L93 (kubernetes.io/docs/reference/storage/volume-types/#emptydir) | "When a Pod is removed from a node for any reason, the data in the `emptyDir` is deleted permanently." |
| 1.2 | A container crash or restart inside the same Pod keeps the emptyDir data. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L96-L97 | "A container crashing does *not* remove a Pod from a node. The data in an `emptyDir` volume is safe across container crashes." |
| 1.3 | General rule: all volumes keep data across container restarts in one Pod. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/volumes.md#L65 | "For any kind of volume in a given Pod, data is preserved across container restarts." |
| 1.4 | Kubernetes itself lists "checkpointing ... for recovery from crashes" as an emptyDir use. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L100-L104 | "checkpointing a long computation for recovery from crashes" |
| 1.5 | `medium: Memory` is tmpfs. Files count against the memory limit of the container that wrote them. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L108-L112 | "If you set the `emptyDir.medium` field to `"Memory"`, Kubernetes mounts a tmpfs (RAM-backed filesystem) for you instead. While tmpfs is very fast, be aware that, unlike disks, files you write count against the memory limit of the container that wrote them." |
| 1.6 | sizeLimit on the disk medium comes out of node ephemeral storage. The volume can run out of space before the limit. Without sizeLimit, Kubernetes sizes the memory medium to node allocatable memory. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L114-L119 | "A size limit can be specified for the default medium, which limits the capacity of the `emptyDir` volume. The storage is allocated from node ephemeral storage. ... the `emptyDir` may run out of capacity before this limit. If no size is specified, memory-backed volumes are sized to node allocatable memory." |
| 1.7 | Memory-backed emptyDir with no sizeLimit can use up to the pod memory limit. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/configuration/manage-resources-containers.md#L388-L389 | "If you do not specify a `sizeLimit` for an `emptyDir` volume, that volume may consume up to that pod's memory limit" |
| 1.8 | The kubelet counts tmpfs emptyDir as memory, not as ephemeral storage. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/ephemeral-storage.md#L105-L106 | "The kubelet tracks `tmpfs` emptyDir volumes as container memory use, rather than as local ephemeral storage." |
| 1.9 | If the Pod uses more than the ephemeral-storage limit (disk emptyDir included), the kubelet evicts the Pod. The eviction deletes the emptyDir (see 1.1). | R + I | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/ephemeral-storage.md#L195-L196 and #L201-L205 | "If a Pod is using more ephemeral storage than you allow it to, the kubelet sets an eviction signal that triggers Pod eviction." |
| 1.10 | Disk emptyDir is on the kubelet root filesystem of the node. By default, it has no isolation. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/volumes.md#L304-L307 | "The storage medium (such as Disk or SSD) of an `emptyDir` volume is determined by the medium of the filesystem holding the kubelet root dir (typically `/var/lib/kubelet`). There is no limit on how much space an `emptyDir` or hostPath volume can consume" |

**Consequence (I):** emptyDir covers goal (1) only for a *container* restart
(crash, OOM kill, liveness failure) in the same Pod. A Deployment rollout,
`kubectl rollout restart`, node drain, eviction or reschedule creates a new
Pod. The new Pod receives a new empty volume. So emptyDir does **not** prevent
a full reload on deploy. A memory-medium emptyDir is worse than no volume for
goal (2). It uses the same RAM budget as the in-memory state (1.5, 1.7).

## 2. PersistentVolumeClaim access modes, Deployments and StatefulSets

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 2.1 | RWO = one *node*. Several Pods on that node can still share it. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/persistent-volumes.md#L626-L629 | "the volume can be mounted as read-write by a single node. ReadWriteOnce access mode still can allow multiple pods to access (read from or write to) that volume when the pods are running on the same node." |
| 2.2 | RWOP = one *Pod* in the whole cluster. It is stable since v1.29 and is for CSI only. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/persistent-volumes.md#L637-L645 | "the volume can be mounted as read-write by a single Pod. Use ReadWriteOncePod access mode if you want to ensure that only one pod across the whole cluster can read that PVC or write to it." / "The `ReadWriteOncePod` access mode is only supported for CSI volumes and Kubernetes version 1.22+." |
| 2.3 | A second Pod that wants an RWOP claim in use does not schedule. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/blog/_posts/2021/read-write-once-pod-access-mode-alpha.md#L60 | "0/1 nodes are available: 1 node has pod using PersistentVolumeClaim with the same name and ReadWriteOncePod access mode." |
| 2.4 | Access modes are not write protection, except RWOP. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/persistent-volumes.md#L665-L669 | "Volume access modes do **not** enforce write protection once the storage has been mounted. ... If the access modes are specified as ReadWriteOncePod, the volume is constrained and can be mounted on only a single Pod." |
| 2.5 | Azure Disk is RWO only. If a Pod on another node mounts it, the result is `Multi-Attach error`. | R | https://learn.microsoft.com/en-us/troubleshoot/azure/azure-kubernetes/storage/fail-to-mount-azure-disk-volume | "Multi-Attach error for volume "<PV/disk-name>" Volume is already used by pod(s) <pod-name>" / "An Azure disk can be mounted only as ReadWriteOnce . This makes it available to one node in AKS. ... If you mount the same disk to a pod on another node, you experience this error because the disk is already attached to a node." |
| 2.6 | Same fact from the AKS CSI page. | R | https://learn.microsoft.com/en-us/azure/aks/azure-disk-csi | "Azure Disks are mounted as ReadWriteOnce and are only available to one node in AKS. For storage volumes that can be accessed by multiple nodes simultaneously, use Azure Files." |
| 2.7 | Deployment `maxSurge` creates Pods above the desired count during a rollout. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/controllers/deployment.md#L1215-L1218 | "`.spec.strategy.rollingUpdate.maxSurge` is an optional field that specifies the maximum number of Pods that can be created over the desired number of Pods." |
| 2.8 | Deployment + RWO PVC + RollingUpdate maxSurge 1, replicas 1: the surge Pod mounts the same PVC while the old Pod still holds it. If the scheduler puts the surge Pod on another node, it waits on Multi-Attach until the old Pod goes. If it goes to the same node, both Pods write the same files at the same time (2.1). With RWOP, the surge Pod never schedules (2.3). The old Pod waits until the new Pod is ready, so the rollout deadlocks. | I | from 2.1, 2.3, 2.5, 2.7 | No Kubernetes page states this combination directly. |
| 2.9 | On upgrade, `Recreate` kills old Pods before it creates new ones. It does not do this on a manual Pod delete. For an "at most" guarantee, Kubernetes points to StatefulSet. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/controllers/deployment.md#L1184-L1193 | "All existing Pods are killed before new ones are created when `.spec.strategy.type==Recreate`." / "If you manually delete a Pod, the lifecycle is controlled by the ReplicaSet and the replacement will be created immediately (even if the old Pod is still in a Terminating state). If you need an "at most" guarantee for your Pods, you should consider using a StatefulSet." |
| 2.10 | StatefulSet guarantees at most one Pod per identity. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/run-application/force-delete-stateful-set-pod.md#L30-L32 | "StatefulSet ensures that, at any time, there is at most one Pod with a given identity running in a cluster. This is referred to as *at most one* semantics provided by a StatefulSet." |
| 2.11 | A StatefulSet rolling update deletes and then recreates each Pod, one at a time, highest ordinal first. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/controllers/statefulset.md#L285-L288 | "the StatefulSet controller will delete and recreate each Pod in the StatefulSet. It will proceed in the same order as Pod termination (from the largest ordinal to the smallest), updating each Pod one at a time." |
| 2.12 | `volumeClaimTemplates` give one PVC per Pod. Kubernetes keeps the PVs when you delete the Pods or the StatefulSet. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/controllers/statefulset.md#L186-L193 | "For each VolumeClaimTemplate entry defined in a StatefulSet, each Pod receives one PersistentVolumeClaim. ... the PersistentVolumes associated with the Pods' PersistentVolume Claims are not deleted when the Pods, or StatefulSet are deleted." |
| 2.13 | On node failure, the replacement Pod keeps its PVC. The cluster attaches the volume to the new node. The default retention policy is `Retain`. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/controllers/statefulset.md#L484-L487 and #L479 | "the StatefulSet retains the existing PVC. The existing volume is unaffected, and the cluster will attach it to the node where the new Pod is about to launch." / "`Retain` (default)" |
| 2.14 | So a StatefulSet rollout is *not* zero-downtime for replicas 1. There is a gap between delete and ready. | I | from 2.11 | None |

## 3. Generic ephemeral volumes, local PVs, Azure Disk, AKS OS disk

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 3.1 | Generic ephemeral volume: the Pod owns the PVC. When you delete the Pod, Kubernetes deletes the PVC and usually the volume. So the volume does not survive a rollout. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/ephemeral-volumes.md#L211-L218 | "a Pod that has generic ephemeral storage is the owner of the PersistentVolumeClaim(s) that provide that ephemeral storage. When the Pod is deleted, the Kubernetes garbage collector deletes the PVC, which then usually triggers deletion of the volume because the default reclaim policy of storage classes is to delete volumes." |
| 3.2 | It is useful only as large scratch space (goal 2 without goal 1). It gives a PVC-sized disk that does not count against node ephemeral storage. | I | from 3.1 | None |
| 3.3 | Local PV: static only and bound to the node. It is not available if the node fails, and data loss is possible. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/reference/storage/volume-types.md#L571-L586 | "Local volumes can only be used as a statically created PersistentVolume. Dynamic provisioning is not supported." / "If a node becomes unhealthy, then the `local` volume becomes inaccessible to the Pod. The Pod using this volume is unable to run. Applications using `local` volumes must be able to tolerate this reduced availability, as well as potential data loss" |
| 3.4 | Azure Disk CSI attaches and detaches disks in batch (faster than in-tree). I found no general attach/detach latency figure in the fetched page. | R / not found | https://learn.microsoft.com/en-us/azure/aks/azure-disk-csi | "In-tree drivers attach or detach disks in serial, while CSI drivers attach or detach disks in batch." |
| 3.5 | After a forced node reboot, the moved Pod can fail with Multi-Attach for a few minutes. This is the only documented time that I found. | R | https://learn.microsoft.com/en-us/troubleshoot/azure/azure-kubernetes/storage/fail-to-mount-azure-disk-volume | "the pod might temporarily fail to start due to a multi-attach error. Solution 2: Typically resolves automatically within 2–3 minutes" |
| 3.6 | LRS disks stay in one zone. ZRS disks are not. | R | https://learn.microsoft.com/en-us/azure/aks/azure-disk-csi | "ZRS disk could be scheduled on the zone or nonzone node, without the restriction that disk volume should be colocated in the same zone as a given node." |
| 3.7 | Ephemeral OS disk data is local to the VM. Azure Storage does not keep it. The ephemeral OS disk does not support stop-deallocate. On AKS nodes that use an ephemeral OS disk, disk emptyDir is on this disk (1.10). | R + I | https://learn.microsoft.com/en-us/azure/virtual-machines/ephemeral-os-disks | "Data written to OS disk is stored on local VM storage and isn't persisted to Azure Storage." |
| 3.8 | Ephemeral NVMe data disks on AKS lose their data when Azure deallocates the VM. | R | https://learn.microsoft.com/en-us/azure/aks/concepts-storage | "non-persistent, host-attached storage that is lost if the VM is deallocated" |

## 4. readOnlyRootFilesystem and the Restricted Pod Security Standard

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 4.1 | `readOnlyRootFilesystem` makes only the container root filesystem read-only. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/configure-pod-container/security-context.md#L47 | "`readOnlyRootFilesystem`: Mounts the container's root filesystem as read-only." |
| 4.2 | Mounted volumes stay writable unless the mount sets `readOnly`. | I (the rro.yaml example supports it, comment "# /mnt-rw/tmpfs is writable") | https://kubernetes.io/docs/concepts/storage/volumes/#recursive-read-only-mounts (example storage/rro.yaml, fetched live) | "# /mnt-rw/tmpfs is writable" |
| 4.3 | Restricted PSS allows emptyDir, ephemeral, persistentVolumeClaim and csi volumes. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/security/pod-security-standards.md#L364-L380 | "The Restricted policy only permits the following volume types." ... "`spec.volumes[*].csi` ... `spec.volumes[*].emptyDir` `spec.volumes[*].ephemeral` `spec.volumes[*].persistentVolumeClaim`" |
| 4.4 | Restricted PSS does not mention `readOnlyRootFilesystem` (it does not require it and does not forbid it). | R (absence: `rg readOnlyRootFilesystem` finds no match in that file) | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/security/pod-security-standards.md | None |
| 4.5 | Restricted PSS requires `runAsNonRoot`. A non-root process must be able to write the volume. `fsGroup` makes the volume group-writable by that GID. | R + I | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/security/pod-security-standards.md#L405-L416; https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/configure-pod-container/security-context.md#L839-L840 | "`fsGroup`: Volumes that support ownership management are modified to be owned and writable by the GID specified in `fsGroup`." |
| 4.6 | fsGroup chown is recursive and slow on big volumes. `fsGroupChangePolicy: OnRootMismatch` limits it. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/configure-pod-container/security-context.md#L369-L374 | "By default, Kubernetes recursively changes ownership and permissions for the contents of each volume to match the `fsGroup` ... For large volumes, checking and changing ownership and permissions can take a lot of time, slowing Pod startup." |

## 5. Docker Compose named volumes

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 5.1 | `docker compose down` removes containers and networks, not named volumes. | R | https://docs.docker.com/reference/cli/docker/compose/down/ | "By default, the only things removed are: Containers for services defined in the Compose file. Networks defined in the networks section of the Compose file. The default network, if one is used." |
| 5.2 | `-v, --volumes` removes named and anonymous volumes. | R | same | "-v, --volumes Remove named volumes declared in the "volumes" section of the Compose file and anonymous volumes attached to containers" |
| 5.3 | Anonymous volumes survive `down`, but the next `up` does not attach them again. Use named volumes. | R | same | "Anonymous volumes are not removed by default. However, as they don’t have a stable name, they are not automatically mounted by a subsequent up . For data that needs to persist between updates, use explicit paths as bind mounts or named volumes." |
| 5.4 | `up` reuses a volume that exists. | R | https://docs.docker.com/reference/compose-file/volumes/ | "Running docker compose up creates the volume if it doesn't already exist. Otherwise, the existing volume is used" |
| 5.5 | Volume contents outlive the container. Several containers can mount one volume. | R | https://docs.docker.com/engine/storage/volumes/ | "A volume's contents exist outside the lifecycle of a given container. ... A given volume can be mounted into multiple containers simultaneously." |
| 5.6 | Named volumes are per project name, unless the volume sets `name:` or `external`. So two projects (the per-run project names of the repo) do not share a cache. | U (Compose adds the project name as a prefix to volume names. I do not quote this here.) | None | None |

## 6. Amazon ECS Fargate

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 6.1 | Fargate task ephemeral storage: 20 GiB default, up to 200 GiB. The containers of the task share it through bind mounts. | R | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/fargate-task-storage.html | "receive a minimum of 20 GiB of ephemeral storage. The total amount of ephemeral storage can be increased, up to a maximum of 200 GiB." |
| 6.2 | ECS removes bind-mount data when all containers that use it stop, for example when the task stops. | R | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/bind-mounts.html | "Bind mounts are tied to the lifecycle of the container that uses them. After all of the containers that use a bind mount are stopped, such as when a task is stopped, the data is removed." |
| 6.3 | The container restart policy restarts a container (also an essential one) in the same task. It does not replace the task. | R | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/container-restart-policy.html | "You can enable a restart policy for each essential and non-essential container ... Amazon ECS can restart the container if it exits, without needing to replace the task. Restart policies are not enabled for containers by default." |
| 6.4 | The AWS docs that I fetched do **not state** if task ephemeral storage or a bind-mount volume survives such an in-place restart. Probably it does (same task, restarted "locally", 6.5). But the 6.2 text "all of the containers ... are stopped" leaves a single-container task unclear. Test this before you rely on it. | U / I | https://aws.amazon.com/about-aws/whats-new/2024/08/amazon-ecs-restart-containers-task-relaunch/ | "restarting individual containers locally, without requiring a full task relaunch" |
| 6.5 | A service deployment replaces tasks, so Fargate ephemeral storage never survives a deploy. | I | from 6.2 | None |
| 6.6 | ECS deletes EBS volumes on Fargate (platform 1.4.0+) when the task ends. For service-managed tasks, you cannot change this. | R | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/configure-ebs-volume.html; https://docs.aws.amazon.com/AmazonECS/latest/developerguide/ebs-volumes.html | "By default, EBS volumes that are attached to tasks are deleted when the task is termi[nated]" / ""deleteOnTermination": true //can't be configured for service-managed tasks, always true" |
| 6.7 | EFS gives tasks shared persistent storage across instances. Of the Fargate options that I found, only EFS survives task replacement. | R + I | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/efs-volumes.html | "your tasks have access to the same persistent storage, no matter the instance on which they land." |
| 6.8 | ECS `readonlyRootFilesystem` maps to `docker run --read-only`. Mounted volumes are separate. | R | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/task_definition_parameters.html | "When this parameter is true, the container is given read-only access to its root file system." |

## 7. Two instances that share one volume (blue/green, surge overlap)

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 7.1 | RWX/RWO/ROX do not enforce write protection. Only RWOP limits the volume to one Pod (see 2.4). Kubernetes gives no writer exclusion on RWX. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/persistent-volumes.md#L665-L669 | (see 2.4) |
| 7.2 | EFS has close-to-open consistency. Its locks are advisory only. The limit is 512 locks per file. | R | https://docs.aws.amazon.com/efs/latest/ug/features.html | "Amazon EFS provides the close-to-open consistency semantics that applications expect from NFS." / "Amazon EFS only supports advisory locking and read/write operations don’t check for conflicting locks before executing." / "Any one particular file can have up to 512 locks across all instances connected and users accessing the file." |
| 7.3 | Since 2.6.12, Linux emulates `flock()` over NFS as a whole-file `fcntl` lock. The lock must have the file open for write. The `local_lock` mount option can make it local only. | R | https://man7.org/linux/man-pages/man2/flock.2.html | "Since Linux 2.6.12, NFS clients support flock () locks by emulating them as fcntl(2) byte-range locks on the entire file. ... in order to place an exclusive lock, the file must be opened for writing. Since Linux 2.6.37, the kernel supports a compatibility mode that allows flock () locks ... to be treated as local; see the discussion of the local_lock option in nfs(5)." |
| 7.4 | Before Linux 5.5, the kernel does not propagate `flock()` over SMB (Azure Files SMB). Since 5.5, it is a mandatory byte-range lock, so other I/O fails with EACCES. | R | https://man7.org/linux/man-pages/man2/flock.2.html | "Up to Linux 5.4, flock () is not propagated over SMB. A file with such locks will not appear locked for remote clients. Since Linux 5.5, flock () locks are emulated with SMB byte-range locks on the entire file. ... the locks are not advisory anymore: any IO on a locked file will always fail with EACCES when done from a separate file descriptor." |
| 7.5 | Azure Files: NFS shares have different lock semantics from SMB. The lock page covers only SMB/REST. I did not find an Azure page that states NFS-share lock semantics. | R / not found | https://learn.microsoft.com/en-us/rest/api/storageservices/managing-file-locks | "NFS file shares have different locking semantics, and support a subset of the FileREST APIs. This topic is not applicable for NFS file shares." |
| 7.6 | So a file lock on a network filesystem is a weak fence (advisory, client-dependent, lease-based on NFS). For single-writer safety, the system should use a fence that it owns, not the shared volume. Examples are a PostgreSQL advisory lock, or a generation number that the system checks in PostgreSQL (the source of truth). | I | from 7.2–7.5 | None |

---

## Decision summary (I unless noted)

1. **No platform gives a free "survives deploy" local disk for a Deployment
   with maxSurge 1.** emptyDir, generic ephemeral volumes, Fargate ephemeral
   storage and Fargate EBS all end with the Pod or task (1.1, 3.1, 6.2, 6.6,
   R).
2. **emptyDir does cover container restarts** (crash, OOM kill) in the same
   Pod (1.2, R). It is the least expensive fix for the crash case. It does
   not use a PVC, and Restricted PSS allows it (4.3, R).
3. **On Kubernetes, a state file that survives a deploy must use a PVC.** An
   RWO disk conflicts with maxSurge 1 (2.5, 2.8). The options are StatefulSet
   (at-most-one, delete then create, 2.10–2.11, R) or Deployment with
   `Recreate` (2.9, R). Both give up the zero-gap rollout to reuse the disk.
   RWOP gives a hard single-Pod guarantee (2.2, R), but it deadlocks a surge
   rollout.
4. **Docker Compose is easy:** a named volume survives `down`/`up`. Only
   `down -v` deletes it (5.1–5.4, R).
5. **Fargate:** only EFS survives task replacement (6.7). EFS is NFS, with
   close-to-open consistency and advisory locks (7.2, R). The ECS in-place
   container restart probably keeps task storage, but AWS does not say so
   (6.4, U).
6. **Never treat the on-disk state as authoritative.** It can disappear (node
   loss, eviction, `down -v`, task stop). Two writers can overlap (RWO on one
   node, RWX, surge). The design must validate the file against PostgreSQL on
   start. If the file is not valid, the design must do a full reload. Fence
   the single writer in PostgreSQL, not with file locks (7.6).

## Not checked / gaps

- I found no primary source for the Azure Disk attach/detach time in a
  normal rollout (only the 2–3 min forced-reboot case, 3.5).
- AWS does not document the effect of the ECS restart policy on ephemeral
  storage (6.4).
- Azure Files NFS lock semantics: I found no Microsoft page (7.5).
- I did not quote the Compose `read_only` service attribute or the volume
  project-name prefix (5.6).
- Cloud SQL / RDS do not apply here (the state file is with the app, not
  the database).
