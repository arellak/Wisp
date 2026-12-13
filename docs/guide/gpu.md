# Use an NVIDIA GPU

Containers in Wisp can use an NVIDIA GPU through WSL, as with Docker Desktop:

```powershell
docker run --rm --gpus all nvcr.io/nvidia/k8s/cuda-sample:vectoradd-cuda12.5.0
```

You need an NVIDIA GPU and a current NVIDIA driver for Windows. That driver
already contains the WSL support; do not install a Linux driver. See
[NVIDIA's WSL guide](https://docs.nvidia.com/cuda/wsl-user-guide/).

## How it works

WSL hands the GPU to the engine's VM as `/dev/dxg`, with the driver libraries in
`/usr/lib/wsl/lib` and the driver store in `/usr/lib/wsl/drivers`. When the
engine starts and finds them, Wisp describes them as the
[CDI](https://github.com/cncf-tags/container-device-interface) device
`nvidia.com/gpu=all`. Wisp does not include NVIDIA Container Toolkit.

- `--gpus all`, `--gpus 1`, `--gpus device=0` and Compose's
  `deploy.resources.reservations.devices` with `capabilities: [gpu]` all give
  the container that device. `--device nvidia.com/gpu=all` works too.
- WSL shares every GPU through the single `/dev/dxg`, so a container that asks
  for a count or a device gets all GPUs of the machine. Docker Desktop behaves
  the same way under WSL.
- The container gets `/dev/dxg`, both folders read-only, and
  `LD_LIBRARY_PATH=/usr/lib/wsl/lib:/usr/local/nvidia/lib:/usr/local/nvidia/lib64`.
  An image that sets its own `LD_LIBRARY_PATH` gets this value instead. Add
  `/usr/lib/wsl/lib` to the image's library path if a program cannot find
  `libcuda.so.1`.
- `nvidia-smi` is at `/usr/lib/wsl/lib/nvidia-smi` inside the container.
- A container without a GPU request gets none of this. The GPU costs nothing
  while no container uses it.

`docker info` lists `nvidia.com/gpu=all` under *Discovered Devices* when the
engine found a GPU. After installing or updating the Windows driver, restart the
engine with `wisp restart`.

## From the app

In **Images → Run**, leave **NVIDIA GPU** blank for the usual behavior, or enter
`all` (or a device index, which under WSL also gives all GPUs). Check the
command preview before running a trusted image. Its `--host` option targets the
same Wisp pipe as the app, even with another Docker context selected.

Wisp asks the engine for its GPUs only when you request one, and stops before
creating the container if there is none. The engine reports device or driver
errors when creating or starting the container. Wisp never installs a driver or
changes your WSL settings.
