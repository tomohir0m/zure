      SUBROUTINE CALC_FLUX
      INCLUDE 'cml.inc'
      INTEGER I, IL, IR
      DO 10 I = 1, NX
         G(I) = R*U(I) - R*U(I)*U(I)
   10 CONTINUE
      DO 20 I = 1, NX
         IL = I - 1
         IR = I + 1
         IF (IL .LT. 1)  IL = NX
         IF (IR .GT. NX) IR = 1
         F(I) = (1.0D0-EPS)*G(I) + 0.5D0*EPS*(G(IL) + G(IR))
   20 CONTINUE
      RETURN
      END
