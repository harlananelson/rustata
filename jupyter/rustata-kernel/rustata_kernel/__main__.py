"""Entrypoint for python -m rustata_kernel."""

from ipykernel.kernelapp import IPKernelApp

from .kernel import RustataKernel


def main() -> None:
    IPKernelApp.launch_instance(kernel_class=RustataKernel)


if __name__ == "__main__":
    main()
