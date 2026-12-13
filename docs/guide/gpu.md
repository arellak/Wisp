# Request an NVIDIA GPU

The standard Wisp image does not include NVIDIA Container Toolkit. This option
is for Linux engines already configured with the `nvidia` runtime and working
GPU support. Under WSL this also needs compatible hardware and a Windows
driver. See [NVIDIA's WSL guide](https://docs.nvidia.com/cuda/wsl-user-guide/)
and [Docker GPU access](https://docs.docker.com/engine/containers/gpu/).

In **Images → Run**, leave **NVIDIA GPU** blank for the usual behavior, enter
`all` to share all available GPUs or enter one device index such as `0`.
Check the command preview before running a trusted image. Its `--host` option
targets the same Wisp pipe as the app, even with another Docker context selected.

Wisp only queries the runtime when you request a GPU. It stops before creating
the container if the Linux engine lacks the named runtime. The runtime list
cannot establish that a specific device works. The engine reports device or
driver errors when creating or starting the container. A failed start can leave
a stopped container. Wisp never installs a driver or changes your WSL settings.
