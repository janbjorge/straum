# One large cache file on Kubernetes (AKS first): limits and design

Scope: a process writes and reads one cache file of 1 to 256 GiB.
This report adds to `research/persistence/k8s.md` (copy:
`/tmp/persist-research/k8s.md`). That file covers emptyDir lifetime
(1.1 to 1.10), RWO and Multi-Attach (2.1 to 2.8), and StatefulSet and
Deployment (2.9 to 2.14). It also covers the zone of an LRS disk (3.6)
and ephemeral OS disks (3.7, 3.8). Last, it covers Restricted PSS and
fsGroup (4.1 to 4.6) and Fargate storage (6.1 to 6.7). This report
cites those rows as "k8s.md N.N".

Tags: R = I read it in the fetched primary source. U = not verified.
I = my inference.

The fetched sources are in `/tmp/persist-research/fmtk8s-src/`. I
pinned the Kubernetes pages to commit `1a529eb0` of kubernetes/website.
I pinned the kernel docs to tag `v6.12`. Microsoft Learn and AWS pages
do not have versions. I fetched them on 2026-12-07.

All times below come from `python3` with 1 GiB = 2^30 bytes and
1 MB/s = 10^6 bytes/s. Azure states "MB/s = 10^6 Bytes per second"
for Ultra Disk (source 1.4).

## 1. Disk throughput and IOPS

### 1.1 Azure managed disks

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.1 | Premium SSD base throughput: P10 100 MB/s, P15 125, P20 150, P30 200, P40 250, P50 250. Base IOPS: P10 500, P15 1,100, P20 2,300, P30 5,000, P40 7,500, P50 7,500. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/disks-types (table "Premium SSD sizes") | "Base provisioned Throughput per disk \| ... \| 100 MB/s \| 125 MB/s \| 150 MB/s \| 200 MB/s \| 250 MB/s \| 250 MB/s" |
| 1.2 | P1 to P20 can burst to 170 MB/s for 30 min. P30 and up can burst to 1,000 MB/s (the table marks this with an asterisk: on-demand burst). | R | same table | "Max burst throughput per disk \| 170 MB/s ... \| 1,000 MB/s*" / "Max burst duration \| 30 min ... \| Unlimited*" |
| 1.3 | Premium SSD v2: baseline 125 MB/s free. You set the throughput separately, up to 2,000 MB/s, at 0.25 MB/s for each IOPS that you set. | R | same page, "Premium SSD v2 throughput" | "All Premium SSD v2 disks have a baseline throughput of 125 MB/s that is free of charge. ... 2,000 MB/s is the maximum throughput supported for disks that have 8,000 IOPS or more." |
| 1.4 | Ultra Disk: up to 10,000 MB/s per disk. | R | same page, "Ultra Disk throughput" | "The maximum throughput limit of an Ultra Disk is 0.25 MB/s for each provisioned IOPS, up to a maximum of 10,000 MB/s per disk (where MB/s = 10^6 Bytes per second)." |
| 1.5 | Standard SSD E10 to E50: "Up to 100 MB/s" base. Burst to 150 MB/s for 30 min on small sizes. Targets hold only 99% of the time. | R | same page, table "Standard SSD sizes" and text | "Base throughput per disk \| Up to 100 MB/s" / "IOPS and throughput up to the limits described in the Standard SSD size table 99% of the time" |
| 1.6 | Azure counts an I/O of at most 256 KiB as one I/O. | R | same page | "For Premium SSDs, each I/O operation less than or equal to 256 KiB of throughput is considered a single I/O operation." |
| 1.7 | Small writes reach the IOPS cap first. P10 at 500 IOPS gives about 2 MB/s with 4 KiB I/Os and about 131 MB/s with 256 KiB I/Os. Buffered writeback merges pages, so this risk applies mainly to O_DIRECT or to many small fsyncs. | I | from 1.1, 1.6 | none |

### 1.2 The VM size caps the disk

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.8 | The VM has its own IOPS and throughput limits. The lower of VM and disk limit applies. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/disks-performance | "Azure VMs have input/output operations per second (IOPS) and throughput limits based on the VM type and size. Managed OS disks and data disks have their own IOPS and throughput limits." / "Your application's performance gets capped when it requests more IOPS or throughput than what is allotted for the virtual machines or attached disks." |
| 1.9 | Dsv5 uncached Premium SSD throughput: D2s_v5 85 MBps, D4s_v5 145, D8s_v5 290, D16s_v5 600, D32s_v5 865. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/sizes/general-purpose/dsv5-series | "Standard_D2s_v5 \| 4 \| 3,750 \| 85 \| 10,000 \| 1,200" ... "Standard_D8s_v5 \| 16 \| 12,800 \| 290" |
| 1.10 | So a D2s_v5 node cannot use the 250 MB/s of a P50. All disks on the node, also the OS disk, share the VM cap. | I | 1.8, 1.9 | none |
| 1.11 | Dsv5 has no local storage and does not support Ephemeral OS Disk. | R | same Dsv5 page | "Local Storage \| None" / "Ephemeral OS Disk \| Not Supported" |

### 1.3 Where emptyDir lives on AKS

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.12 | The node pool property `kubeletDiskType` puts emptyDir, container runtime data and kubelet ephemeral storage on the OS disk (`OS`) or the temp disk (`Temporary`). | R | https://learn.microsoft.com/en-us/rest/api/aks/agent-pools/create-or-update (enum KubeletDiskType) | "Determines the placement of emptyDir volumes, container runtime data root, and Kubelet ephemeral storage." / "OS Kubelet will use the OS disk for its data." / "Temporary Kubelet will use the temporary disk for its data." |
| 1.13 | With a managed OS disk, AKS selects the OS disk tier from the vCPU count. The tiers are: 1-7 vCPU P10 (100), 8-15 P15 (125), 16-63 P20 (150), 64+ P30 (200). Microsoft recommends at least 512 G. | R | https://learn.microsoft.com/en-us/azure/aks/concepts-storage ("Managed OS disks") | "1 - 7 P10/128G 500 100 ... 8 - 15 P15/256G 1100 125 ... 16 - 63 P20/512G 2300 150 ... 64+ P30/1024G 5000 200" / "We recommend a minimum disk size of 512 G if Ephemeral OS disks can't be used." |
| 1.14 | AKS uses an ephemeral OS disk by default when the VM size allows it. Its default size follows the VM temp storage when that is at least 128 GiB. | R | same page | "When you don't explicitly request Azure managed disks for the OS, AKS defaults to ephemeral OS if possible" / "AKS by default provisions an Ephemeral OS disk with a size that scales according to the total temp storage of the VM SKU so long as the temp is at least 128 GiB." |
| 1.15 | An ephemeral OS disk on temp disk placement shares the IOPS of the temp disk. On NVMe placement it has the IOPS of the NVMe disks. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/ephemeral-os-disks | "If Ephemeral OS disk is using Temp Disk Placement, it shares the IOPS(input/output operations per second) with temp disk. If Ephemeral OS disk is using NVMe Disk Placement, it provides the IOPS(input/output operations per second) of NVMe disks being used." |
| 1.16 | On a Dsv5 node pool (1.11) the disk emptyDir is on a managed OS disk at 100 to 200 MB/s (1.13). Images, logs and other Pods use the same disk. | I | 1.11 to 1.13, k8s.md 1.10 | none |

### 1.4 Local NVMe (Lsv3)

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.17 | Lsv3 NVMe: L8s_v3 1 x 1.92 TB, 400,000 IOPS, 2,000 MBps. L16s_v3 4,000 MBps. L32s_v3 8,000 MBps. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/sizes/storage-optimized/lsv3-series | "Standard_L8s_v3 \| 1 \| 80 \| 1 \| 1.92 \| 400,000 \| 2,000" |
| 1.18 | A stop or a deallocation deletes the NVMe data. Azure does not guarantee higher numbers. | R | same page | "NVMe disk throughput can go higher than the specified numbers. However, higher performance isn't guaranteed. Local NVMe disks are ephemeral. Data is lost on these disks if you stop or deallocate your VM." |
| 1.19 | AKS recommends Azure Container Storage to use NVMe data disks as volumes. The kubelet does not use them on its own. | R + I | https://learn.microsoft.com/en-us/azure/aks/concepts-storage ("Ephemeral NVMe data disks") | "To simplify management and provisioning of ephemeral NVMe data disks in AKS, use Azure Container Storage." |

### 1.5 AWS

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 1.20 | gp3: baseline 3,000 IOPS and 125 MiB/s. Up to 80,000 IOPS and 2,000 MiB/s for more cost. | R | https://docs.aws.amazon.com/ebs/latest/userguide/general-purpose.html | "gp3 volumes deliver a consistent baseline throughput performance of 125 MiB/s" / "volume sizes up to 64 TiB, up to 80,000 IOPS, and up to 2,000 MiB/s of throughput." |
| 1.21 | Fargate ephemeral storage size: 20 to 200 GiB (k8s.md 6.1). I found no throughput or IOPS figure on the Fargate storage page. | R / not found | https://docs.aws.amazon.com/AmazonECS/latest/developerguide/fargate-task-storage.html | (the page has no performance figure. It gives only size and encryption.) |
| 1.22 | EC2 instance EBS bandwidth caps gp3 like the Azure VM cap. | U | not fetched | none |

### 1.6 Save and load times

| File | 100 MB/s (P10 OS disk) | 150 MB/s (P20) | 290 MB/s (D8s_v5 cap) | 2,000 MB/s (L8s_v3 NVMe) |
|---|---|---|---|---|
| 10 GiB | 107 s | 72 s | 37 s | 5 s |
| 50 GiB | 537 s | 358 s | 185 s | 27 s |
| 250 GiB | 2684 s | 1790 s | 926 s | 134 s |

Tag I: arithmetic from 1.1, 1.9, 1.13, 1.17. These are best-case
sequential numbers. Bursts (1.2) can make short runs faster.

## 2. Memory: page cache and the container limit

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 2.1 | The cgroup v2 memory controller charges page cache to the cgroup. | R | https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst#L1210 | "Userland memory - page cache and anonymous memory." |
| 2.2 | `memory.max` is the hard limit. The OOM killer runs when usage reaches it and the kernel cannot reclaim. | R | https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst#L1300-L1304 | "Memory usage hard limit. ... If a cgroup's memory usage reaches this limit and can't be reduced, the OOM killer is invoked in the cgroup." |
| 2.3 | `memory.stat` shows `file`, `file_dirty` and `file_writeback` per cgroup. | R | https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst#L1445-L1492 | "file_dirty Amount of cached filesystem data that was modified but not yet written back to disk" |
| 2.4 | Dirty limits apply per cgroup, against the memory that the cgroup limit allows. The kernel enforces the stricter of the system state and the cgroup state. | R | https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst#L2040-L2042, #L2077-L2079 | "Both system-wide and per-cgroup dirty memory states are examined and the more restrictive of the two is enforced." / "These ratios apply the same to cgroup writeback with the amount of available memory capped by limits imposed by the memory controller" |
| 2.5 | Per-cgroup writeback works only on ext2, ext4, btrfs, f2fs and xfs. | R | https://github.com/torvalds/linux/blob/v6.12/Documentation/admin-guide/cgroup-v2.rst#L2044-L2047 | "Currently, cgroup writeback is implemented on ext2, ext4, btrfs, f2fs, and xfs. On other filesystems, all writeback IOs are attributed to the root cgroup." |
| 2.6 | Kubernetes: the memory limit is the cgroup limit, and the OOM killer acts on it. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/configuration/manage-resources-containers.md#L306-L308 | "The memory limit defines a memory limit for that cgroup. If the container tries to allocate more memory than this limit, the Linux kernel out-of-memory subsystem activates" |
| 2.7 | For node eviction, the kubelet does not count `inactive_file` as used. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L97-L99 | "The kubelet excludes inactive_file (the number of bytes of file-backed memory on the inactive LRU list) from its calculation, as it assumes that memory is reclaimable under pressure." |
| 2.8 | The kubelet counts `active_file` as used. Heavy local I/O can then cause node memory pressure and eviction. Kubernetes suggests memory request = limit for such containers. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L542-L557 | "The kubelet treats `active_file` memory areas as not reclaimable. For workloads that make intensive use of block-backed local storage ... the kubelet is liable to observe this as high resource use and taint the node as experiencing memory pressure - triggering pod eviction." / "You can work around that behavior by setting the memory limit and memory request the same for containers likely to perform intensive I/O activity." |
| 2.9 | Eviction order puts first the Pods whose usage exceeds the request. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L345-L353 | "`BestEffort` or `Burstable` pods where the usage exceeds requests." |
| 2.10 | Effect for us: a GiB-scale save adds page cache to a cgroup that already holds GiB of cells. Clean pages are reclaimable. Dirty pages are not reclaimable until writeback ends. A burst of dirty pages near the limit gives throttle stalls or, in the worst case, OOM. | I | 2.1 to 2.4 | none |
| 2.11 | `POSIX_FADV_DONTNEED` does not free dirty pages. Call fsync or fdatasync first. | R | https://man7.org/linux/man-pages/man2/posix_fadvise.2.html | "Any unwritten dirty pages will not be freed. If the application wishes to ensure that dirty pages will be released, it should call fsync(2) or fdatasync(2) first." |
| 2.12 | Rust std has `File::sync_data`. It may skip metadata. | R | https://doc.rust-lang.org/std/fs/struct.File.html (std 1.100.1) | "This function is similar to sync_all, except that it might not synchronize file metadata to the filesystem." |
| 2.13 | std has no `posix_fadvise`. The URL `std/os/unix/fs/fn.fadvise.html` returns 404, and the `OpenOptionsExt` page lists only `mode` and `custom_flags`. | R (absence) | https://doc.rust-lang.org/std/os/unix/fs/trait.OpenOptionsExt.html | "fn mode(&mut self, mode: u32) -> &mut Self; fn custom_flags(&mut self, flags: i32) -> &mut Self;" |
| 2.14 | `custom_flags` passes raw open flags. The doc example uses `libc::O_NOFOLLOW`, so std itself does not give the `O_DIRECT` constant. | R | same page | "Pass custom flags to the flags argument of open." / "options.custom_flags(libc::O_NOFOLLOW);" |
| 2.15 | The `O_DIRECT` value differs between x86_64 and aarch64 Linux. A hard-coded number is not portable. | U | not fetched | none |
| 2.16 | O_DIRECT can set alignment rules for buffers, lengths and offsets. Misaligned I/O can fail with EINVAL or fall back to buffered I/O. | R | /tmp/persist-research/src/man_open (man7 open(2)), NOTES "O_DIRECT" | "The O_DIRECT flag may impose alignment restrictions on the length and address of user-space buffers and the file offset of I/Os. ... they can either fail with EINVAL or fall back to buffered I/O." |
| 2.17 | Linux provides `sync_file_range(2)` as a related call. std does not wrap it. | R (see-also list) / U (std absence not checked page by page) | https://man7.org/linux/man-pages/man2/posix_fadvise.2.html | "SEE ALSO ... sync_file_range(2)" |

## 3. Ephemeral storage

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 3.1 | The kubelet measures disk emptyDir, logs and writable layers, and evicts a Pod over its limit. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/ephemeral-storage.md#L186-L205 | "`emptyDir` volumes, except _tmpfs_ `emptyDir` volumes" ... "If a Pod is using more ephemeral storage than you allow it to, the kubelet sets an eviction signal that triggers Pod eviction." |
| 3.2 | The pod limit is the sum of the container limits plus emptyDir use. | R | same, #L201-L205 | "if the sum of the local ephemeral storage usage from all containers and also the Pod's `emptyDir` volumes exceeds the overall Pod storage limit, then the kubelet also marks the Pod for eviction." |
| 3.3 | With periodic scans, the kubelet does not count a deleted file that is still open. That file still uses disk space. | R | same, #L232-L239 | "In this mode, the kubelet does not track open file descriptors for deleted files." |
| 3.4 | emptyDir `sizeLimit` and the eviction that deletes the emptyDir: see k8s.md 1.6 and 1.9. | R (cited) | k8s.md 1.6, 1.9 | none |
| 3.5 | `nodefs` holds disk emptyDir and `/var/lib/kubelet`. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L122-L124 | "`nodefs`: The node's main filesystem, used for local disk volumes, emptyDir volumes not backed by memory, log storage, ephemeral storage, and more." |
| 3.6 | Default hard thresholds on Linux: `memory.available<100Mi`, `nodefs.available<10%`, `imagefs.available<15%`, `nodefs.inodesFree<5%`. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L234-L241; https://github.com/kubernetes/kubernetes/blob/v1.34.0/pkg/kubelet/eviction/defaults_linux.go#L23-L28 | "- `nodefs.available<10%`" / `"nodefs.available":   "10%",` |
| 3.7 | A hard threshold has no grace period. The kubelet kills Pods at once. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/scheduling-eviction/node-pressure-eviction.md#L227-L228 and #L24-L26 | "A hard eviction threshold has no grace period. When a hard eviction threshold is met, the kubelet kills pods immediately without graceful termination" |
| 3.8 | During a save, the old file and the temp file exist together. Peak use is about 2 x file size. That peak counts against the ephemeral-storage limit and against `nodefs`. | I | 3.1, 3.5, write recipe | none |
| 3.9 | Example: a 128 GiB P10 OS disk reaches `nodefs.available<10%` when less than about 12.8 GiB is free. Two copies of a 50 GiB file cannot fit there next to images. | I | 1.13, 3.6 | none |

## 4. Shutdown

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 4.1 | The kubelet sends SIGTERM, waits the grace period, then sends KILL. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/pods/pod-termination.md#L22-L30 | "first sending a TERM (aka. SIGTERM) signal, with a grace period timeout, to the main process in each container. Once the grace period has expired, the KILL signal is sent to any remaining processes" |
| 4.2 | The default `terminationGracePeriodSeconds` is 30 s. | R | same, #L84 | "The default `terminationGracePeriodSeconds` setting is 30 seconds." |
| 4.3 | `preStop` and the SIGTERM handler share one grace period. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/containers/container-lifecycle-hooks.md#L88-L97 | "This grace period applies to the total time it takes for both the `PreStop` hook to execute and for the Container to stop normally." |
| 4.4 | After the grace period the runtime sends SIGKILL to all processes in the Pod. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/pods/pod-termination.md#L129-L131 | "The container runtime sends `SIGKILL` to any processes still running in any container in the Pod." |
| 4.5 | Hard node-pressure eviction uses a 0 s grace period (3.7). An in-place `RestartAllContainers` also skips the grace period. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/pods/pod-lifecycle.md#L506-L508 | "The configured `terminationGracePeriodSeconds` is not respected, and any configured `preStop` hooks are not executed." |
| 4.6 | A final save at SIGTERM fits only if it ends before the grace period. With 30 s, a 10 GiB file takes 72 s at 150 MB/s (1.6). The save fails often for GiB files. | I | 4.2, 1.6 | none |
| 4.7 | SIGKILL during a save leaves a partial temp file. The rename never happened, so the old file stays whole. The dirty pages of the temp file stay in the page cache. The kernel writes them later. They are waste, not lost data. | I | write recipe, 2.3 | none |

## 5. Topology and how to move the file

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 5.1 | LRS disks are zone-bound. ZRS disks are not (k8s.md 3.6). | R (cited) | k8s.md 3.6 | none |
| 5.2 | On AKS 1.29 and later the default disk storage class uses ZRS. An LRS class must be explicit, and it cannot attach in another zone. | R | https://learn.microsoft.com/en-us/azure/aks/availability-zones-overview | "By default, Kubernetes versions 1.29 and later use Azure Managed Disks by using zone-redundant storage for Persistent Volume Claims (PVCs)." / "attaching a disk to a node in a different zone isn't supported." |
| 5.3 | ZRS has more write latency than LRS. The scale targets are the same. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/disks-redundancy | "Except for more write latency, disks using ZRS are identical to disks using LRS, they have the same scale targets." |
| 5.4 | ZRS is only for Premium SSD and Standard SSD. Premium SSD v2 and Ultra are LRS only. | R | same page | "ZRS for managed disks is only supported with Premium SSD and Standard SSD managed disks. ZRS for managed disks isn't supported with Premium SSD v2 managed disks or Ultra Disks." |
| 5.5 | Premium SSD v2 supports only the cache mode None. | R | https://learn.microsoft.com/en-us/azure/aks/azure-disk-csi | "PremiumV2_LRS only supports None caching mode." |
| 5.6 | A PVC can start from a VolumeSnapshot through `dataSource`. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/storage/volume-snapshots.md#L290-L291 | "You can provision a new volume, pre-populated with data from a snapshot, by using the _dataSource_ field in the `PersistentVolumeClaim` object." |
| 5.7 | AKS enables the snapshot controller with `--enable-snapshot-controller`. | R | https://learn.microsoft.com/en-us/azure/aks/azure-disk-csi | "To enable the snapshot controller, include the --enable-snapshot-controller parameter in the command." |
| 5.8 | A disk made from a Premium SSD or Standard SSD snapshot hydrates in the background and can be slower until then. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/disks-instant-access-snapshots | "During this process, the disk might experience temporary performance degradation until the background data copy completes." |
| 5.9 | Premium SSD v2 and Ultra snapshots are not usable until the background copy ends, unless you set instant access. | R | https://learn.microsoft.com/en-us/azure/virtual-machines/disks-incremental-snapshots | "Incremental snapshots of Ultra Disk and Premium SSD v2 disks can't be used until the background data copy finishes unless you enable instant access when you create the snapshot." |
| 5.10 | A disk snapshot taken while we write is crash-consistent at best. The rename recipe and the CRC make such a copy safe. The reader sees the old file or the new file, and it rejects a torn file. | I | write recipe | none |
| 5.11 | fsGroup recursive ownership change is slow on big volumes. Use `fsGroupChangePolicy: OnRootMismatch` (k8s.md 4.6). With one large file the cost is mostly per inode, so it is small. | R (cited) + I | k8s.md 4.6 | none |

## 6. Probes during a long load

| # | Claim | Tag | Source | Quote |
|---|---|---|---|---|
| 6.1 | With a startup probe, liveness and readiness probes wait until it succeeds. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/pods/probes.md#L32-L36 | "If a startup probe is configured, Kubernetes does not execute liveness or readiness probes until the startup probe succeeds, allowing the application time to finish its initialization." |
| 6.2 | A startup probe that fails kills the container. | R | same, #L39-L40 | "If the startup probe fails, the kubelet kills the container, and the container is subjected to its [restart policy]" |
| 6.3 | Size `failureThreshold * periodSeconds` for the worst-case start. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/configure-pod-container/configure-liveness-readiness-startup-probes.md#L306-L309 | "set up a startup probe with the same command, HTTP or TCP check, with a `failureThreshold * periodSeconds` long enough to cover the worst case startup time." |
| 6.4 | A failed readiness probe does not kill the container. It only removes the Pod from Service traffic. Kubernetes names "load large data" as the use case. | R | https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/concepts/workloads/pods/probes.md#L261; https://github.com/kubernetes/website/blob/1a529eb007f229af0261883815156abdab496655/content/en/docs/tasks/configure-pod-container/configure-liveness-readiness-startup-probes.md#L343-L349 | "For a failed readiness probe, the kubelet continues running the container that failed checks" / "an application might need to load large data or configuration files during startup ... you don't want to kill the application, but you don't want to send it requests either." |
| 6.5 | The worst case at start is not the file read. It is a bad file followed by a full reload from PostgreSQL. | I | design | none |

## Optimizations and pitfalls for us

1. **Peak disk use is two file sizes.** The temp file and the old file
   exist together during a save (3.8). Defence: set the ephemeral-storage
   limit or the PVC size to at least 2 x the largest file plus logs. Check
   free space with `statvfs` before a save. Skip the save when space is
   short. Make sure that the save does not push the node below
   `nodefs.available<10%` (3.6). Hard eviction kills all Pods at once (3.7).
2. **Default AKS nodes give a slow emptyDir.** On Dsv5 the emptyDir is on
   a managed OS disk at 100 to 200 MB/s. Images and logs use the same disk
   (1.11, 1.13, 1.16). Defence: for large files, use a PVC or a node pool
   with an ephemeral OS disk on temp or NVMe placement (1.14, 1.15).
   Another option is `kubeletDiskType: Temporary` (1.12). Document the expected MB/s per
   option in the operator guide.
3. **The VM size caps the disk.** A fast disk on a small VM gives the VM
   cap, for example 290 MBps on D8s_v5 (1.8, 1.9). Defence: calculate the
   save time from min(disk MB/s, VM uncached MB/s). Log the measured MB/s of
   each save and load.
4. **Save time must fit the interval.** A 250 GiB file takes 926 s at
   290 MB/s and 2684 s at 100 MB/s (1.6). Defence: never start a save
   while another save runs. Measure the last save time and keep the interval well
   above it. Expose save duration and bytes as metrics.
5. **Premium SSD v2 is the best value disk, but it is LRS only.** It gives
   125 MB/s free and up to 2,000 MB/s (1.3). It has no ZRS (5.4) and no host
   cache (5.5). Defence: choose per deployment between ZRS Premium SSD,
   which can move zones (5.2, 5.3), and Premium SSD v2. Premium SSD v2 is
   faster and cheaper but pins the Pod to one zone. A cache can accept the
   LRS case, because a file that is not there only causes a reload.
6. **Dirty page cache counts against the memory limit.** A buffered save
   of many GiB fills `file_dirty` in the cgroup (2.1, 2.3, 2.4). Defence:
   call `File::sync_data` after each fixed chunk, so that dirty pages
   stay bounded (2.11, 2.12). Tune the chunk size by test (for example
   every 64 to 256 MiB). This uses only std. It also spreads the I/O and makes the final
   fsync short.
7. **Clean cache pages can still trigger node eviction.** Pages that the
   process touches twice go to `active_file`. The kubelet counts
   `active_file` as used (2.8). Defence: write and checksum in one pass. Do not read the
   new file back to verify it. Set memory request = limit, as Kubernetes
   advises for I/O-heavy containers (2.8, 2.9).
8. **Do not use O_DIRECT now.** std gives no constant and no fadvise
   (2.13, 2.14). The flag value is not portable (2.15). Alignment rules
   vary (2.16). macOS has no `O_DIRECT` (macOS absence: U). Defence:
   keep buffered I/O plus chunked `sync_data`. Examine this decision
   again only if a measurement shows page cache pressure that chunked
   sync cannot fix.
9. **Use large I/O sizes.** Small writes reach the disk IOPS cap first
   (1.6, 1.7). Defence: write through a buffer of at least 1 MiB. Read
   with large sequential reads. This is most important if the server uses O_DIRECT
   later.
10. **A save at SIGTERM rarely fits in 30 s.** (4.2, 4.6.) Defence: the
    periodic save is the main path. At SIGTERM, start a final save only if
    the estimate (bytes / last measured MB/s) fits in the time left of
    `terminationGracePeriodSeconds`. If not, stop the save that runs and
    delete its temp file. Raise `terminationGracePeriodSeconds` in the
    chart only with that estimate in mind. A deploy then resumes from the
    last periodic file, which is stale but valid.
11. **SIGKILL and hard eviction leave a temp file.** (4.4, 4.5, 4.7.)
    Defence: use one fixed temp name in the same directory. At start,
    delete any temp file before the first save. Never read a temp file.
12. **An open deleted file still uses disk.** (3.3.) Defence: close the
    old file handle after rename and after load. Do not keep a read
    handle on a replaced file.
13. **Probes can kill a slow load.** (6.1 to 6.3.) Defence: make the
    startup probe check only that the process runs and makes progress.
    Gate the readiness probe on "load done" (6.4). Then a slow file read
    or a full reload from PostgreSQL (6.5) never kills the container.
    Document the probe values in the Helm chart.
14. **Snapshots can carry the file, but restored disks are slow at
    first.** (5.6 to 5.9.) Defence: treat a restored volume as a normal
    start. The CRC check rejects a torn file (5.10). Expect a slow first
    read during hydration. A snapshot is an option for operators, not a
    feature of the server.
15. **Do not write the cache to the container writable layer.** It counts
    as ephemeral storage (3.1). It is also the overlay filesystem, and the
    kernel docs do not list that filesystem for cgroup writeback (2.5). Defence: always
    write to a mounted volume path from configuration.
16. **Fargate is small.** Fargate gives 20 to 200 GiB of task storage
    (1.21, k8s.md 6.1). The task storage must hold 2 x the file (item 1).
    Defence: document a max file size for Fargate. The documents give no
    throughput figure, so measure it.

## Not verified

- EC2 instance EBS bandwidth caps for gp3 (1.22).
- Fargate ephemeral storage throughput and IOPS (1.21).
- `O_DIRECT` numeric value per architecture (2.15), and that macOS has
  no `O_DIRECT` (only `F_NOCACHE`).
- If std wraps `sync_file_range` anywhere (2.17).
- How fast pages move from `inactive_file` to `active_file` on one
  sequential read (item 7 is inference).
- The real dirty-page limit inside a Pod cgroup with default
  `vm.dirty_ratio` on AKS node images (2.4 gives the rule, not the
  number).
- Attach and detach time of an Azure Disk in a normal rollout (also a gap
  in k8s.md).
- Real MB/s on AKS nodes. All numbers here are vendor targets. Measure
  with the server's own save before you set a chart default.
