**This is NOT used in Qubes YET. But will be in the upcoming TECHNICAL PREVIEW of virtio-gpu support. Preview means preview, this is still in-development and not production quality.**

# qubes-vhost-frontend

This is a `vhost-user` frontend server — a daemon that lets "unmodified" [vhost-user] device backends to serve [Xen] guests (x86-64 PVH), providing `virtio-mmio` devices to the guest kernel.
We use it with [qubes-virtgpu-host].

That "unmodified" is in big scare quotes because only backends that have Xen-specific memory mapping code, such those using the [vm-memory] crate, are supported.
However, our interest for Qubes OS is not in sharing backends between different hypervisors, but in running backends securely.
And this setup makes us happy because of the **privilege separation** it provides.

`qubes-vhost-frontend` is the only privileged component here (having access to `/dev/xen/privcmd` and the `xenstored` socket), and it's only responsible for device initialization and forwarding config space I/O requests.
The device backend itself does *not* need anything like that, it only gets `gntdev` to work with grants.

This codebase has been forked from [xen-vhost-frontend] made by Viresh Kumar at Linaro (on aarch64), who also did a lot of the heavy lifting upstreaming the prerequisites to the kernel (thank you!!)
The history also goes all the way back to EPAM's [virtio-disk] (in C).
And as with all virtualization-related Rust codebases, it may contain trace amounts of [crosvm] and [Cloud Hypervisor] code :)

Quite a bit of refactoring and simplification has been done, and this daemon properly communicates with the guest over xenbus to coordinate device setup, which is required with PVH domains — we can't just do what Arm does and pretend to not be Xen-specific at all, there's no generic interrupt controller around.
The corresponding Linux changes are not upstream yet!! Patches will be sent soon.

[vhost-user]: https://qemu-project.gitlab.io/qemu/interop/vhost-user.html
[Xen]: https://xenproject.org/
[qubes-virtgpu-host]: https://github.com/QubesOS/qubes-virtgpu-host
[xen-vhost-frontend]: https://github.com/vireshk/xen-vhost-frontend
[vm-memory]: https://crates.io/crates/vm-memory
[virtio-disk]: https://github.com/xen-troops/virtio-disk
[crosvm]: https://crosvm.dev/book/
[Cloud Hypervisor]: https://www.cloudhypervisor.org/

## Development

Documenting more details is TBD.

The following script can be used to provision a device without toolstack support:

```bash
#!/bin/bash
D=$1 # domain passed as argument
DEV=16 # gpu
SIZE=4K
TY=virtio-mmio

xenstore-write /local/domain/$D/device/$TY/$DEV/state 0
xenstore-chmod -r /local/domain/$D/device/$TY/$DEV w$D

xenstore-write /local/domain/0/backend/$TY/$D/$DEV/frontend /local/domain/$D/device/$TY/$DEV
xenstore-write /local/domain/0/backend/$TY/$D/$DEV/frontend-id $D
xenstore-write /local/domain/0/backend/$TY/$D/$DEV/type virtio,device$DEV
xenstore-write /local/domain/0/backend/$TY/$D/$DEV/base 0x207000000
xenstore-write /local/domain/0/backend/$TY/$D/$DEV/size $SIZE
xenstore-chmod -r /local/domain/0/backend/$TY/$D/$DEV r$D

xenstore-write /local/domain/$D/device/$TY/$DEV/backend /local/domain/0/backend/$TY/$D/$DEV
xenstore-write /local/domain/$D/device/$TY/$DEV/backend-id 0
xenstore-write /local/domain/$D/device/$TY/$DEV/state 1
xenstore-write /local/domain/0/backend/$TY/$D/$DEV/state 1
```

## License

`qubes-virtgpu-host` is available under a dual MIT/Apache-2 license.
