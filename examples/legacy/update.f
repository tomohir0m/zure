      SUBROUTINE UPDATE
      INCLUDE 'cml.inc'
      INTEGER I
      DO 10 I = 1, NX
         U(I) = F(I)
   10 CONTINUE
      RETURN
      END

      SUBROUTINE OUTPUT(IT)
      INCLUDE 'cml.inc'
      INTEGER IT, I
      WRITE(*,'(I6,4ES24.15)') IT, (U(I), I=1,NX,8)
      END
